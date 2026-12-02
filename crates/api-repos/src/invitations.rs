use std::collections::BTreeSet;
use std::sync::Arc;

use http::HeaderName;
use http::header::LINK;
use hubdouble_admin::{Admin, Registrar, SeedCtx};
use hubdouble_auth::{Actor, installation_selects, repo_role};
use hubdouble_model::node_id::Part;
use hubdouble_model::{
    Access, Account, AccountKind, ApiError, Grant, MembershipState, Repo, RepoRole, Requirement,
    Scope, Timestamp, TokenKind, node_id,
};
use hubdouble_render::{Repository, SimpleUser, Urls};
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{
    Accounts, Deleted, Entity, Installations, Memberships, Repos, Rows, Tx, TxMut,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::collaborators;

const NODE_PREFIX: &str = "RI";
const LIFETIME_SECONDS: i64 = 7 * 24 * 60 * 60;
const LIST_DOCS: &str =
    "https://docs.github.com/rest/collaborators/invitations#list-repository-invitations";
const ACCEPT_DOCS: &str =
    "https://docs.github.com/rest/collaborators/invitations#accept-a-repository-invitation";
const DECLINE_DOCS: &str =
    "https://docs.github.com/rest/collaborators/invitations#decline-a-repository-invitation";
const INVITE_SCOPES: &[&str] = &["public_repo", "repo", "repo:invite"];

const REPO_READ: Requirement = Requirement {
    any_of: &[
        Grant::read("administration"),
        Grant::read("private_repository_invitations"),
    ],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
const REPO_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
const MINE_READ: Requirement = Requirement {
    any_of: &[Grant::read("administration")],
    all_of: &[],
    scope: Scope::User,
    scopes: INVITE_SCOPES,
};
const MINE_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::User,
    scopes: INVITE_SCOPES,
};

const MINIMAL_REPOSITORY: [&str; 46] = [
    "id",
    "node_id",
    "name",
    "full_name",
    "private",
    "owner",
    "html_url",
    "description",
    "fork",
    "url",
    "archive_url",
    "assignees_url",
    "blobs_url",
    "branches_url",
    "collaborators_url",
    "comments_url",
    "commits_url",
    "compare_url",
    "contents_url",
    "contributors_url",
    "deployments_url",
    "downloads_url",
    "events_url",
    "forks_url",
    "git_commits_url",
    "git_refs_url",
    "git_tags_url",
    "hooks_url",
    "issue_comment_url",
    "issue_events_url",
    "issues_url",
    "keys_url",
    "labels_url",
    "languages_url",
    "merges_url",
    "milestones_url",
    "notifications_url",
    "pulls_url",
    "releases_url",
    "stargazers_url",
    "statuses_url",
    "subscribers_url",
    "subscription_url",
    "tags_url",
    "teams_url",
    "trees_url",
];

pub(crate) type Invitations = Rows<Invitation>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Invitation {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) invitee_id: i64,
    pub(crate) inviter_id: i64,
    pub(crate) role: RepoRole,
    pub(crate) created_at: Timestamp,
}

impl Entity for Invitation {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.invitee_id)
    }
}

impl Invitation {
    fn expired(&self, now: Timestamp) -> bool {
        now >= self.created_at.plus_seconds(LIFETIME_SECONDS)
    }
}

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<Invitations>().on_delete(forget);
    let rest = &mut *r.rest;
    rest.handle("repos/list-invitations", REPO_READ, list);
    rest.handle("repos/update-invitation", REPO_WRITE, update);
    rest.handle("repos/delete-invitation", REPO_WRITE, delete);
    rest.handle(
        "repos/list-invitations-for-authenticated-user",
        MINE_READ,
        mine,
    );
    rest.handle(
        "repos/accept-invitation-for-authenticated-user",
        MINE_WRITE,
        accept,
    );
    rest.handle(
        "repos/decline-invitation-for-authenticated-user",
        MINE_WRITE,
        decline,
    );
    seed(r.admin);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    match deleted {
        Deleted::Repo(repo) => tx.table_mut::<Invitations>().remove_in_repo(repo.id),
        Deleted::Account(account) => tx
            .table_mut::<Invitations>()
            .remove_where(|i| i.invitee_id == account.id || i.inviter_id == account.id),
        Deleted::Team(_) | Deleted::Environment(_) | Deleted::Installation(_) => {}
    }
    Ok(())
}

pub(crate) fn administers(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    match actor {
        Actor::User { user, .. } => repo_role(tx, user.id, repo) == Some(RepoRole::Admin),
        Actor::Installation { .. } => true,
        Actor::Anonymous | Actor::App { .. } => false,
    }
}

pub(crate) fn object_body(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    let body = ctx.raw_body();
    let object = matches!(
        body.iter().find(|b| !b.is_ascii_whitespace()),
        None | Some(b'{' | b'n')
    );
    if object || serde_json::from_slice::<Value>(body).is_err() {
        return Ok(());
    }
    Err(ApiError::unprocessable(
        "Invalid request.\n\nThe request body is not an object.",
    ))
}

pub(crate) fn sender(ctx: &Ctx<'_>) -> Result<Arc<Account>, ApiError> {
    ctx.actor()
        .account()
        .cloned()
        .ok_or_else(|| ApiError::internal("a write without an acting account"))
}

pub(crate) fn invite(
    tx: &mut TxMut<'_>,
    repo_id: i64,
    user_id: i64,
    sender_id: i64,
    asked: Option<RepoRole>,
    created_at: Timestamp,
) -> Result<Arc<Invitation>, ApiError> {
    let pending = tx
        .table::<Invitations>()
        .children(user_id)
        .find(|i| i.repo_id == repo_id)
        .cloned();
    if let Some(held) = pending {
        if held.expired(created_at) {
            tx.table_mut::<Invitations>().remove(held.id);
        } else if asked.is_none_or(|role| role == held.role) {
            return Ok(held);
        } else if let Some(role) = asked {
            let changed = Invitation {
                role,
                ..(*held).clone()
            };
            tx.table_mut::<Invitations>().replace(changed.clone())?;
            return Ok(Arc::new(changed));
        }
    }
    let invitation = Invitation {
        id: tx.next_id(),
        repo_id,
        invitee_id: user_id,
        inviter_id: sender_id,
        role: asked.unwrap_or(RepoRole::Write),
        created_at,
    };
    Ok(tx.table_mut::<Invitations>().insert(invitation)?)
}

pub(crate) fn pending_role(
    tx: &Tx,
    repo: &Repo,
    user_id: i64,
    now: Timestamp,
) -> Result<Option<RepoRole>, ApiError> {
    let owner = crate::owner(tx, repo)?;
    Ok(tx
        .table::<Invitations>()
        .children(user_id)
        .find(|i| i.repo_id == repo.id && !i.expired(now))
        .map(|i| granted_role(owner, i)))
}

pub(crate) fn withdraw(tx: &mut TxMut<'_>, repo_id: i64, user_id: i64) {
    let pending: Vec<i64> = tx
        .table::<Invitations>()
        .children(user_id)
        .filter(|i| i.repo_id == repo_id)
        .map(|i| i.id)
        .collect();
    tx.table_mut::<Invitations>().remove_all(pending);
}

pub(crate) fn cancel_sent_by(tx: &mut TxMut<'_>, repo_id: i64, inviter_id: i64) {
    let sent: Vec<i64> = tx
        .table::<Invitations>()
        .in_repo(repo_id)
        .filter(|i| i.inviter_id == inviter_id)
        .map(|i| i.id)
        .collect();
    tx.table_mut::<Invitations>().remove_all(sent);
}

fn minimal_repository(urls: &Urls, repo: &Repo, owner: &Account) -> Result<Value, ApiError> {
    let rendered = serde_json::to_value(Repository::new(urls, repo, owner))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Value::Object(mut all) = rendered else {
        return Err(ApiError::internal("a repository renders as an object"));
    };
    let mut kept = Map::new();
    for key in MINIMAL_REPOSITORY {
        if let Some(value) = all.remove(key) {
            kept.insert(key.to_owned(), value);
        }
    }
    Ok(Value::Object(kept))
}

#[derive(Serialize)]
struct View {
    id: i64,
    node_id: String,
    repository: Value,
    invitee: SimpleUser,
    inviter: SimpleUser,
    permissions: &'static str,
    created_at: Timestamp,
    url: String,
    html_url: String,
    expired: bool,
}

fn granted_role(owner: &Account, invitation: &Invitation) -> RepoRole {
    if owner.kind == AccountKind::Organization {
        invitation.role
    } else {
        RepoRole::Write
    }
}

pub(crate) fn render(
    tx: &Tx,
    urls: &Urls,
    invitation: &Invitation,
    now: Timestamp,
) -> Result<Value, ApiError> {
    let repo = tx
        .table::<Repos>()
        .get(invitation.repo_id)
        .ok_or_else(ApiError::not_found)?;
    let owner = crate::owner(tx, repo)?;
    let accounts = tx.table::<Accounts>();
    let view = View {
        id: invitation.id,
        node_id: node_id::encode(
            NODE_PREFIX,
            &[
                Part::Int(0),
                Part::Int(invitation.repo_id),
                Part::Int(invitation.id),
            ],
        ),
        repository: minimal_repository(urls, repo, owner)?,
        invitee: SimpleUser::new(urls, accounts.author(invitation.invitee_id)),
        inviter: SimpleUser::new(urls, accounts.author(invitation.inviter_id)),
        permissions: granted_role(owner, invitation).as_str(),
        created_at: invitation.created_at,
        url: format!("{}/user/repository_invitations/{}", urls.api, invitation.id),
        html_url: format!("{}/{}/{}/invitations", urls.web, owner.login, repo.name),
        expired: invitation.expired(now),
    };
    serde_json::to_value(view).map_err(|e| ApiError::internal(e.to_string()))
}

pub(crate) fn paged<T, R: Serialize>(
    ctx: &Ctx<'_>,
    rows: &[T],
    mut render: impl FnMut(&T) -> Result<R, ApiError>,
) -> Result<Reply, ApiError> {
    let Page { page, per_page } = ctx.page_params()?;
    let start = (page - 1).saturating_mul(per_page).min(rows.len());
    let end = start.saturating_add(per_page).min(rows.len());
    let rendered = rows[start..end]
        .iter()
        .map(&mut render)
        .collect::<Result<Vec<R>, ApiError>>()?;
    let reply = Reply::json(&rendered)?;
    if rows.is_empty() {
        return Ok(reply);
    }
    match ctx.link_header(page, rows.len().div_ceil(per_page)) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

fn page(ctx: &Ctx<'_>, rows: &[&Arc<Invitation>]) -> Result<Reply, ApiError> {
    let now = ctx.now();
    paged(ctx, rows, |i| render(ctx.tx(), ctx.urls(), i, now))
}

fn token_reaches(tx: &Tx, actor: &Actor, invitation: &Invitation, needed: Access) -> bool {
    let Actor::User { token, .. } = actor else {
        return false;
    };
    let Some(repo) = tx.table::<Repos>().get(invitation.repo_id) else {
        return false;
    };
    if let Some(app_id) = token.app_id.filter(|_| token.kind == TokenKind::User) {
        return tx
            .table::<Installations>()
            .of(app_id, repo.owner_id)
            .is_some_and(|i| {
                let granted = i.permissions.get("administration").copied();
                let held = if token.permissions.is_empty() {
                    granted
                } else {
                    token
                        .permissions
                        .get("administration")
                        .copied()
                        .min(granted)
                };
                let scoped = token.installation_id.is_some();
                i.suspended_at.is_none()
                    && token.installation_id.is_none_or(|id| id == i.id)
                    && installation_selects(i, repo)
                    && (!scoped
                        || token
                            .repo_ids
                            .as_ref()
                            .is_none_or(|ids| ids.contains(&repo.id)))
                    && held >= Some(needed)
            });
    }
    let private = repo.is_private();
    token
        .scopes
        .iter()
        .any(|s| s == "repo" || s == "repo:invite" || (s == "public_repo" && !private))
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    sso(ctx, repo)?;
    if !administers(ctx.tx(), ctx.actor(), repo) {
        return Err(
            ApiError::forbidden("Must have admin rights to Repository.").with_docs(LIST_DOCS)
        );
    }
    let rows: Vec<&Arc<Invitation>> = ctx.tx().table::<Invitations>().in_repo(repo.id).collect();
    page(ctx, &rows)
}

fn in_repo(ctx: &Ctx<'_>) -> Result<Arc<Invitation>, ApiError> {
    sso(ctx, ctx.repo()?)?;
    let id = ctx.param_i64("invitation_id")?;
    let repo_id = ctx.repo()?.id;
    ctx.tx()
        .table::<Invitations>()
        .get(id)
        .filter(|i| i.repo_id == repo_id)
        .cloned()
        .ok_or_else(ApiError::not_found)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Permissions {
    Read,
    Triage,
    Write,
    Maintain,
    Admin,
}

impl Permissions {
    fn role(self) -> RepoRole {
        match self {
            Permissions::Read => RepoRole::Read,
            Permissions::Triage => RepoRole::Triage,
            Permissions::Write => RepoRole::Write,
            Permissions::Maintain => RepoRole::Maintain,
            Permissions::Admin => RepoRole::Admin,
        }
    }
}

#[derive(Deserialize)]
struct Update {
    #[serde(default, deserialize_with = "crate::deploy_keys::present")]
    permissions: Option<String>,
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let held = in_repo(ctx)?;
    object_body(ctx)?;
    let body: Update = ctx.body()?;
    let asked = body
        .permissions
        .map(|name| {
            serde_json::from_value::<Permissions>(Value::String(name))
                .map(Permissions::role)
                .map_err(|e| ApiError::unprocessable(format!("Invalid request.\n\n{e}")))
        })
        .transpose()?;
    let org_owned = crate::owner(ctx.tx(), ctx.repo()?)?.kind == AccountKind::Organization;
    let asked = asked.filter(|_| org_owned);
    let changed = match asked {
        Some(role) if role != held.role => {
            let changed = Invitation {
                role,
                ..(*held).clone()
            };
            ctx.tx_mut()?
                .table_mut::<Invitations>()
                .replace(changed.clone())?;
            changed
        }
        _ => (*held).clone(),
    };
    Reply::json(&render(ctx.tx(), ctx.urls(), &changed, ctx.now())?)
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let held = in_repo(ctx)?;
    ctx.tx_mut()?.table_mut::<Invitations>().remove(held.id);
    Ok(Reply::empty())
}

fn signed_in_user(ctx: &Ctx<'_>) -> Result<Arc<Account>, ApiError> {
    match ctx.actor() {
        Actor::User { user, .. } => Ok(user.clone()),
        Actor::Anonymous | Actor::App { .. } | Actor::Installation { .. } => {
            Err(ApiError::not_found())
        }
    }
}

pub(crate) fn sso(ctx: &Ctx<'_>, repo: &Repo) -> Result<(), ApiError> {
    let Actor::User { user, .. } = ctx.actor() else {
        return Ok(());
    };
    let member = ctx
        .tx()
        .table::<Memberships>()
        .of(repo.owner_id, user.id)
        .is_some_and(|m| m.state == MembershipState::Active);
    if member {
        hubdouble_auth::require_sso(ctx.tx(), ctx.actor(), repo)?;
        crate::require_org_sso(ctx.tx(), ctx.actor(), repo)
    } else {
        Ok(())
    }
}

fn mine(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = signed_in_user(ctx)?;
    let tx = ctx.tx();
    let mut rows: Vec<&Arc<Invitation>> = Vec::new();
    let mut needs_sso: BTreeSet<i64> = BTreeSet::new();
    for invitation in tx.table::<Invitations>().children(user.id) {
        if !token_reaches(tx, ctx.actor(), invitation, Access::Read) {
            continue;
        }
        let Some(repo) = tx.table::<Repos>().get(invitation.repo_id) else {
            continue;
        };
        if sso(ctx, repo).is_err() {
            needs_sso.insert(repo.owner_id);
        } else {
            rows.push(invitation);
        }
    }
    let mut reply = page(ctx, &rows)?;
    if matches!(ctx.actor(), Actor::User { token, .. } if token.app_id.is_none()) {
        reply = reply.header(
            HeaderName::from_static("x-accepted-oauth-scopes"),
            &INVITE_SCOPES.join(", "),
        )?;
    }
    if needs_sso.is_empty() {
        return Ok(reply);
    }
    let ids: Vec<String> = needs_sso.iter().map(i64::to_string).collect();
    reply.header(
        HeaderName::from_static("x-github-sso"),
        &format!("partial-results; organizations={}", ids.join(",")),
    )
}

fn own(ctx: &Ctx<'_>) -> Result<(Arc<Account>, Arc<Invitation>), ApiError> {
    let user = signed_in_user(ctx)?;
    let id = ctx.param_i64("invitation_id")?;
    let invitation = ctx
        .tx()
        .table::<Invitations>()
        .get(id)
        .filter(|i| {
            i.invitee_id == user.id && token_reaches(ctx.tx(), ctx.actor(), i, Access::Read)
        })
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    if !token_reaches(ctx.tx(), ctx.actor(), &invitation, Access::Write) {
        return Err(
            ApiError::forbidden("Resource not accessible by integration")
                .with_header("X-Accepted-GitHub-Permissions", "administration=write"),
        );
    }
    Ok((user, invitation))
}

fn accept(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (user, invitation) = own(ctx)?;
    if invitation.expired(ctx.now()) {
        return Err(ApiError::not_found());
    }
    let repo = writable(ctx, &invitation, ACCEPT_DOCS)?;
    if collaborators::outside_of_internal_root(ctx.tx(), &repo, user.id) {
        return Err(collaborators::outside_fork_refused());
    }
    let role = granted_role(crate::owner(ctx.tx(), &repo)?, &invitation);
    let tx = ctx.tx_mut()?;
    tx.table_mut::<Invitations>().remove(invitation.id);
    if repo.owner_id != user.id && !repo.collaborators.iter().any(|c| c.user_id == user.id) {
        collaborators::grant(tx, &repo, &user, Some(role), user.id)?;
    }
    Ok(Reply::empty())
}

fn writable(
    ctx: &Ctx<'_>,
    invitation: &Invitation,
    docs: &'static str,
) -> Result<Arc<Repo>, ApiError> {
    let repo = ctx
        .tx()
        .table::<Repos>()
        .get(invitation.repo_id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    sso(ctx, &repo)?;
    if repo.archived {
        return Err(ApiError::new(403, hubdouble_auth::ARCHIVED_REST).with_docs(docs));
    }
    Ok(repo)
}

fn decline(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (_, invitation) = own(ctx)?;
    writable(ctx, &invitation, DECLINE_DOCS)?;
    ctx.tx_mut()?
        .table_mut::<Invitations>()
        .remove(invitation.id);
    Ok(Reply::empty())
}

fn seed(admin: &mut Admin) {
    admin.kind("repository_invitation", seed_invitation);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvitationSeed {
    repository: String,
    invitee: String,
    inviter: Option<String>,
    permission: Option<Permissions>,
    created_at: Option<String>,
}

pub(crate) fn seeded_repository(tx: &Tx, full_name: &str) -> Result<Arc<Repo>, ApiError> {
    let unknown = || ApiError::unprocessable("No such repository");
    let (owner, name) = full_name.split_once('/').ok_or_else(unknown)?;
    let owner = tx.table::<Accounts>().by_login(owner).ok_or_else(unknown)?;
    tx.table::<Repos>()
        .by_name(owner.id, name)
        .cloned()
        .ok_or_else(unknown)
}

pub(crate) fn seeded_person(tx: &Tx, login: &str) -> Result<Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)
        .cloned()
        .ok_or_else(|| ApiError::unprocessable(format!("No such user: {login}")))
}

fn seed_invitation(ctx: &mut SeedCtx<'_>, body: Value) -> Result<(), ApiError> {
    let seed: InvitationSeed =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let repo = seeded_repository(&ctx.tx, &seed.repository)?;
    let person = seeded_person(&ctx.tx, &seed.invitee)?;
    if person.id == repo.owner_id {
        return Err(collaborators::owner_refused());
    }
    let sent_by = match seed.inviter.as_deref() {
        Some(login) => seeded_person(&ctx.tx, login)?.id,
        None if crate::owner(&ctx.tx, &repo)?.kind == AccountKind::Organization => {
            return Err(ApiError::unprocessable(
                "inviter is required for a repository of an organization",
            ));
        }
        None => repo.owner_id,
    };
    let created_at = match seed.created_at.as_deref() {
        Some(text) => Timestamp::parse(text)
            .map_err(|_| ApiError::unprocessable("created_at is not an RFC 3339 time"))?,
        None => ctx.clock.now(),
    };
    let role = seed.permission.map_or(RepoRole::Write, Permissions::role);
    let org_owned = crate::owner(&ctx.tx, &repo)?.kind == AccountKind::Organization;
    if !org_owned && role != RepoRole::Write {
        return Err(ApiError::unprocessable(
            "a personal repository invites collaborators with write only",
        ));
    }
    invite(
        &mut ctx.tx,
        repo.id,
        person.id,
        sent_by,
        Some(role),
        created_at,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use hubdouble_model::{
        Account, AccountKind, ApiError, Repo, RepoRole, SquashMergeCommitMessage,
        SquashMergeCommitTitle, Timestamp, Visibility, node_id,
    };
    use hubdouble_store::{Accounts, Deleted, Repos, StoreBuilder};

    use super::{Invitation, Invitations, forget};
    use crate::deploy_keys::{DeployKey, DeployKeys};

    fn account(id: i64, login: &str, kind: AccountKind) -> Account {
        Account {
            id,
            node_id: node_id::entity(node_id::USER, id),
            login: login.to_owned(),
            kind,
            name: None,
            email: None,
            company: None,
            blog: None,
            location: None,
            bio: None,
            twitter_username: None,
            description: None,
            site_admin: false,
            verified_email: true,
            sso_enforced: false,
            app_id: None,
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
        }
    }

    fn repo(id: i64, owner_id: i64, name: &str) -> Repo {
        Repo {
            id,
            node_id: node_id::entity(node_id::REPOSITORY, id),
            owner_id,
            name: name.to_owned(),
            description: None,
            homepage: None,
            language: None,
            topics: Vec::new(),
            visibility: Visibility::Private,
            fork_of: None,
            default_branch: "main".to_owned(),
            archived: false,
            disabled: false,
            is_template: false,
            has_issues: true,
            has_projects: true,
            has_wiki: true,
            has_discussions: false,
            allow_merge_commit: true,
            allow_squash_merge: true,
            allow_rebase_merge: true,
            squash_merge_commit_title: SquashMergeCommitTitle::CommitOrPrTitle,
            squash_merge_commit_message: SquashMergeCommitMessage::CommitMessages,
            allow_auto_merge: false,
            delete_branch_on_merge: false,
            collaborators: Vec::new(),
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
            pushed_at: None,
        }
    }

    #[test]
    fn deleting_an_owner_an_invitee_or_an_inviter_leaves_no_invitation_or_deploy_key() {
        // Given two repositories of one owner and one of another, a deploy key on each, and
        // invitations on each, one of them to and one from a user deleted on their own
        let mut builder = StoreBuilder::new();
        builder
            .register_table::<Invitations>()
            .register_table::<DeployKeys>()
            .on_delete(forget)
            .on_delete(crate::deploy_keys::forget);
        let store = builder.build();
        store
            .update(|tx| {
                for a in [
                    account(1, "owner", AccountKind::User),
                    account(2, "invitee", AccountKind::User),
                    account(3, "other", AccountKind::User),
                    account(4, "elsewhere", AccountKind::User),
                ] {
                    tx.table_mut::<Accounts>().insert(a)?;
                }
                tx.table_mut::<Repos>().insert(repo(10, 1, "one"))?;
                tx.table_mut::<Repos>().insert(repo(11, 1, "two"))?;
                tx.table_mut::<Repos>().insert(repo(12, 4, "kept"))?;
                for (id, repo_id, invitee_id, inviter_id) in [
                    (20, 10, 2, 4),
                    (21, 11, 3, 1),
                    (22, 12, 3, 4),
                    (23, 12, 2, 3),
                    (24, 12, 2, 4),
                ] {
                    tx.table_mut::<Invitations>().insert(Invitation {
                        id,
                        repo_id,
                        invitee_id,
                        inviter_id,
                        role: RepoRole::Write,
                        created_at: Timestamp::SEED,
                    })?;
                }
                for (id, repo_id) in [(30, 10), (31, 11), (32, 12)] {
                    tx.table_mut::<DeployKeys>().insert(DeployKey {
                        id,
                        repo_id,
                        key: format!("ssh-ed25519 key{id}"),
                        title: String::new(),
                        read_only: true,
                        added_by_id: None,
                        token_id: None,
                        created_at: Timestamp::SEED,
                        last_used: None,
                    })?;
                }
                Ok(())
            })
            .unwrap_or_else(|e| panic!("seed the rows: {e}"));

        // When the owner of the first two repositories is deleted, and then the user who was
        // invited to the third and sent one invitation there
        store
            .update(|tx| {
                for id in [1, 3] {
                    let gone = tx
                        .table::<Accounts>()
                        .get(id)
                        .cloned()
                        .ok_or_else(ApiError::not_found)?;
                    tx.delete(&Deleted::Account(gone))?;
                }
                Ok(())
            })
            .unwrap_or_else(|e| panic!("delete the accounts: {e}"));

        // Then no invitation or deploy key of the deleted repositories, to the deleted invitee or
        // from the deleted inviter is left, and the other repository keeps the rest
        let (invitations, keys) = store
            .view(|tx| {
                let invitations: Vec<i64> =
                    tx.table::<Invitations>().iter().map(|i| i.id).collect();
                let keys: Vec<i64> = tx.table::<DeployKeys>().iter().map(|k| k.id).collect();
                Ok((invitations, keys))
            })
            .unwrap_or_else(|e| panic!("read the rows: {e}"));
        assert_eq!(invitations, vec![24]);
        assert_eq!(keys, vec![32]);
    }
}
