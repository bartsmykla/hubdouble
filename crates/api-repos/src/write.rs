use std::sync::Arc;

use http::header::LOCATION;
use http::{Method, StatusCode};
use hubdouble_admin::Registrar;
use hubdouble_auth::{ARCHIVED_REST, Actor};
use hubdouble_git::{EntryMode, FileChange, Git, Signature};
use hubdouble_model::{
    Account, AccountKind, ApiError, Collaborator, Grant, Installation, MembershipState, OrgRole,
    Repo, RepoRole, RepositorySelection, Requirement, Scope, SquashMergeCommitMessage,
    SquashMergeCommitTitle, Team, TeamRepo, Timestamp, Token, TokenKind, Visibility, node_id,
};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{
    Accounts, Deleted, Installations, Memberships, RepoRedirects, Repos, Teams, Tokens, Tx, TxMut,
};
use serde::Deserialize;
use serde_json::Map;

use crate::edit::{self, Edit, NAME_TAKEN, Text, field_error};
use crate::listings::Viewer;
use crate::settings::{self, Settings, SettingsBody};

const CREATE_GRANTS: &[Grant] = &[
    Grant::write("administration"),
    Grant::write("repository_creation"),
];
const CREATE_FOR_USER: Requirement = Requirement {
    any_of: CREATE_GRANTS,
    all_of: &[],
    scope: Scope::User,
    scopes: &["public_repo", "repo"],
};
const CREATE_IN_ORG: Requirement = Requirement {
    any_of: CREATE_GRANTS,
    all_of: &[],
    scope: Scope::Org,
    scopes: &["public_repo", "repo"],
};
const UPDATE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
const DELETE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &["delete_repo"],
};

const UPDATE_DOCS: &str = "https://docs.github.com/rest/repos/repos#update-a-repository";
const DEFAULT_BRANCH: &str = "main";

pub(crate) fn register(r: &mut Registrar<'_>) {
    let refresh_workflows = r
        .rest
        .entries()
        .any(|entry| entry.operation_id == "actions/get-workflow");
    let rest = &mut *r.rest;
    rest.handle(
        "repos/create-for-authenticated-user",
        CREATE_FOR_USER,
        create_for_user,
    );
    rest.handle("repos/create-in-org", CREATE_IN_ORG, create_in_org);
    let update: hubdouble_rest::Handler = if refresh_workflows {
        update_with_workflows
    } else {
        update
    };
    rest.handle("repos/update", UPDATE, update);
    rest.handle("repos/delete", DELETE, delete);
    rest.extra(
        Method::PATCH,
        "/repositories/{repository_id}",
        "repos/update-by-id",
        UPDATE,
        update,
    );
    rest.extra(
        Method::DELETE,
        "/repositories/{repository_id}",
        "repos/delete-by-id",
        DELETE,
        delete,
    );
}

#[derive(Deserialize)]
struct CreateBody {
    name: Option<String>,
    description: Option<String>,
    homepage: Option<String>,
    private: Option<bool>,
    visibility: Option<String>,
    team_id: Option<i64>,
    auto_init: Option<bool>,
    #[serde(flatten)]
    settings: SettingsBody,
}

#[derive(Deserialize)]
struct UpdateBody {
    name: Option<String>,
    #[serde(default)]
    description: Text,
    #[serde(default)]
    homepage: Text,
    private: Option<bool>,
    visibility: Option<String>,
    default_branch: Option<String>,
    archived: Option<bool>,
    #[serde(flatten)]
    settings: SettingsBody,
}

fn filled(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.is_empty())
}

fn creation_failed(field: &str, code: &str, message: Option<&str>) -> ApiError {
    ApiError::unprocessable("Repository creation failed.")
        .with_error(field_error(field, code, message))
}

fn private_scope(actor: &Actor, visibility: Visibility) -> Result<(), ApiError> {
    match actor {
        Actor::User { token, .. }
            if visibility != Visibility::Public
                && token.kind == TokenKind::Personal
                && !token.scopes.iter().any(|s| s == "repo") =>
        {
            Err(
                ApiError::forbidden("Resource not accessible by personal access token")
                    .with_header("X-Accepted-OAuth-Scopes", "repo"),
            )
        }
        _ => Ok(()),
    }
}

fn signature(account: &Account, time: Timestamp) -> Signature {
    Signature {
        name: account
            .name
            .clone()
            .unwrap_or_else(|| account.login.clone()),
        email: account.email.clone().unwrap_or_else(|| {
            format!("{}+{}@users.noreply.github.com", account.id, account.login)
        }),
        time,
        offset_minutes: 0,
    }
}

fn readme(name: &str, description: Option<&str>) -> String {
    match description {
        Some(d) => format!("# {name}\n{d}\n"),
        None => format!("# {name}\n"),
    }
}

fn team_of(
    tx: &Tx,
    actor: &Actor,
    org: &Account,
    team_id: Option<i64>,
) -> Result<Option<Arc<Team>>, ApiError> {
    let Some(id) = team_id.filter(|_| org.kind == AccountKind::Organization) else {
        return Ok(None);
    };
    let viewer = Viewer::of(tx, actor, org.id);
    tx.table::<Teams>()
        .get(id)
        .filter(|t| t.org_id == org.id && viewer.sees(t))
        .cloned()
        .map(Some)
        .ok_or_else(|| creation_failed("team_id", "invalid", None))
}

fn new_repo(
    tx: &mut TxMut<'_>,
    owner: &Account,
    name: String,
    visibility: Visibility,
    body: &mut CreateBody,
    now: Timestamp,
) -> Repo {
    let id = tx.next_id();
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id: owner.id,
        name,
        description: filled(body.description.take()),
        homepage: filled(body.homepage.take()),
        language: None,
        topics: Vec::new(),
        visibility,
        fork_of: None,
        default_branch: DEFAULT_BRANCH.to_owned(),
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
        created_at: now,
        updated_at: now,
        pushed_at: Some(now),
    }
}

fn initial_commit(
    tx: &mut TxMut<'_>,
    git: &Git,
    repo: &Repo,
    author: &Account,
    now: Timestamp,
) -> Result<(), ApiError> {
    let text = readme(&repo.name, repo.description.as_deref());
    let changes = [FileChange::Write {
        path: "README.md".to_owned(),
        data: text.into_bytes().into(),
        mode: EntryMode::File,
    }];
    git.commit(
        tx,
        repo.id,
        author.id,
        &repo.default_branch,
        None,
        &changes,
        "Initial commit",
        &signature(author, now),
        &Signature::web_flow(now),
        true,
    )?;
    Ok(())
}

fn app_grant(tx: &Tx, actor: &Actor) -> Result<(), ApiError> {
    let Actor::User { token, user } = actor else {
        return Ok(());
    };
    let Some(app) = token.app_id.filter(|_| token.kind == TokenKind::User) else {
        return Ok(());
    };
    let granted = tx
        .table::<Installations>()
        .of(app, user.id)
        .filter(|i| i.suspended_at.is_none())
        .is_some_and(|i| {
            CREATE_GRANTS.iter().any(|g| {
                i.permissions
                    .get(g.permission)
                    .is_some_and(|a| *a >= g.access)
            })
        });
    if granted {
        Ok(())
    } else {
        Err(
            ApiError::forbidden("Resource not accessible by integration").with_header(
                "X-Accepted-GitHub-Permissions",
                "administration=write; repository_creation=write",
            ),
        )
    }
}

fn owns_org(tx: &Tx, org: &Account, user: &Account) -> bool {
    tx.table::<Memberships>()
        .of(org.id, user.id)
        .is_some_and(|m| m.state == MembershipState::Active && m.role == OrgRole::Admin)
}

fn select(tx: &mut TxMut<'_>, actor: &mut Actor, repo_id: i64) -> Result<(), ApiError> {
    let Actor::Installation {
        installation,
        token,
        ..
    } = actor
    else {
        return Ok(());
    };
    if installation.repository_selection == RepositorySelection::Selected
        && let Some(current) = tx.table::<Installations>().get(installation.id).cloned()
    {
        let mut selecting = Installation::clone(&current);
        selecting.repo_ids.push(repo_id);
        *installation = Arc::new(selecting.clone());
        tx.table_mut::<Installations>().replace(selecting)?;
    }
    if token.repo_ids.is_some()
        && let Some(current) = tx.table::<Tokens>().get(token.id).cloned()
    {
        let mut reaching = Token::clone(&current);
        if let Some(ids) = reaching.repo_ids.as_mut() {
            ids.push(repo_id);
        }
        *token = Arc::new(reaching.clone());
        tx.table_mut::<Tokens>().replace(reaching)?;
    }
    Ok(())
}

fn create(ctx: &mut Ctx<'_>, owner: &Arc<Account>) -> Result<Reply, ApiError> {
    let mut body: CreateBody = ctx.body()?;
    body.settings.for_create();
    let mut actor = ctx.actor().clone();
    let sender = actor
        .account()
        .cloned()
        .ok_or_else(|| ApiError::new(401, "Requires authentication"))?;
    let name = match body.name.take() {
        Some(name) if !name.is_empty() => edit::valid_name(&name)
            .map_err(|_| creation_failed("name", "custom", Some("name is invalid")))?,
        _ => return Err(creation_failed("name", "missing_field", None)),
    };
    let visibility = edit::asked_visibility(body.visibility.as_deref(), body.private)?
        .unwrap_or(Visibility::Public);
    if visibility == Visibility::Internal && owner.kind != AccountKind::Organization {
        return Err(creation_failed("visibility", "invalid", None));
    }
    private_scope(&actor, visibility)?;
    if owner.kind == AccountKind::Organization
        && sender.kind == AccountKind::User
        && body.settings.deletes_branches()
        && !owns_org(ctx.tx(), owner, &sender)
    {
        return Err(creation_failed("delete_branch_on_merge", "invalid", None));
    }
    if ctx.tx().table::<Repos>().by_name(owner.id, &name).is_some() {
        return Err(creation_failed("name", "custom", Some(NAME_TAKEN)));
    }
    let team = team_of(ctx.tx(), &actor, owner, body.team_id)?;
    let now = ctx.now();
    let urls = ctx.urls().clone();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let mut repo = new_repo(tx, owner, name, visibility, &mut body, now);
    let mut kept = Settings {
        allow_forking: owner.kind != AccountKind::Organization || !repo.is_private(),
        ..Settings::default()
    };
    body.settings.apply(&mut repo, &mut kept)?;
    if owner.kind == AccountKind::Organization && sender.kind == AccountKind::User {
        repo.collaborators.push(Collaborator {
            user_id: sender.id,
            role: RepoRole::Admin,
        });
    }
    let id = repo.id;
    tx.table_mut::<Repos>().insert(repo.clone())?;
    settings::store(tx, id, kept);
    select(tx, &mut actor, id)?;
    tx.table_mut::<RepoRedirects>()
        .get_mut()
        .claim(&owner.login, &repo.name);
    if let Some(team) = team {
        let mut granted = Team::clone(&team);
        granted.repos.push(TeamRepo {
            repo_id: id,
            role: RepoRole::Read,
        });
        tx.table_mut::<Teams>().replace(granted)?;
    }
    crate::emit(tx, "repository", "created", id, sender.id, Map::new());
    if body.auto_init == Some(true) {
        initial_commit(tx, git, &repo, &sender, now)?;
    }
    let repo = tx
        .table::<Repos>()
        .get(id)
        .cloned()
        .ok_or_else(|| ApiError::internal("the new repository is gone"))?;
    let answer = crate::repos::full(tx, &urls, &actor, &repo)?;
    Reply::json(&answer)?.status(StatusCode::CREATED).header(
        LOCATION,
        &format!("{}/repos/{}/{}", urls.api, owner.login, repo.name),
    )
}

fn create_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner = match ctx.actor() {
        Actor::User { user, .. } => user.clone(),
        Actor::Installation { installation, .. } => ctx
            .tx()
            .table::<Accounts>()
            .get(installation.account_id)
            .cloned()
            .ok_or_else(ApiError::not_found)?,
        Actor::Anonymous | Actor::App { .. } => {
            return Err(ApiError::new(401, "Requires authentication"));
        }
    };
    app_grant(ctx.tx(), ctx.actor())?;
    create(ctx, &owner)
}

fn create_in_org(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner = ctx
        .tx()
        .table::<Accounts>()
        .by_login(ctx.param("org")?)
        .filter(|a| a.kind == AccountKind::Organization)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    create(ctx, &owner)
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    change(ctx, false)
}

fn update_with_workflows(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    change(ctx, true)
}

fn change(ctx: &mut Ctx<'_>, refresh_workflows: bool) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    crate::require_org_sso(ctx.tx(), ctx.actor(), &repo)?;
    let body: UpdateBody = ctx.body()?;
    if repo.archived && body.archived != Some(false) {
        return Err(ApiError::forbidden(ARCHIVED_REST).with_docs(UPDATE_DOCS));
    }
    let owner = crate::owner(ctx.tx(), &repo)?;
    let asked = edit::asked_visibility(body.visibility.as_deref(), body.private)?;
    if asked == Some(Visibility::Internal) && owner.kind != AccountKind::Organization {
        return Err(edit::invalid("visibility", "invalid", None));
    }
    let actor = ctx.actor().clone();
    private_scope(&actor, asked.unwrap_or(Visibility::Public))?;
    let sender = actor.account().map_or(repo.owner_id, |a| a.id);
    let edit = Edit {
        name: body.name.as_deref().map(edit::valid_name).transpose()?,
        owner: None,
        description: body.description,
        homepage: body.homepage,
        default_branch: body.default_branch,
        topics: None,
        archived: body.archived,
        visibility: body.visibility,
        private: body.private,
        settings: body.settings,
    };
    let now = ctx.now();
    let urls = ctx.urls().clone();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let new = edit::change(tx, git, now, &repo, edit, sender, refresh_workflows)?;
    Reply::json(&crate::repos::full(tx, &urls, &actor, &new)?)
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    crate::require_org_sso(ctx.tx(), ctx.actor(), &repo)?;
    let sender = ctx.actor().account().map_or(repo.owner_id, |a| a.id);
    let tx = ctx.tx_mut()?;
    crate::emit(tx, "repository", "deleted", repo.id, sender, Map::new());
    tx.delete(&Deleted::Repo(repo))?;
    Ok(Reply::empty())
}
