use std::collections::BTreeSet;

use hubdouble_admin::SeedCtx;
use hubdouble_model::{
    Access, AccountKind, ApiError, Installation, MembershipState, OrgRole, RepositorySelection,
    Timestamp, node_id,
};
use hubdouble_render::SimpleUser;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Installations, Memberships, Repos, Rows, Tx, TxMut};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{APP, app, seeded_app};

const NODE_PREFIX: &str = "IR";

/// A request of a user to install an App on an account, which only GitHub's web flow makes.
/// A request made without an installation is pending until one exists; a request made beside an
/// installation asks for more access and is pending until a write of that installation grants
/// more access or another installation takes its place. A request for a repository is pending
/// until an installation has access to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationRequest {
    pub id: i64,
    pub app_id: i64,
    pub account_id: i64,
    pub requester_id: i64,
    pub created_at: Timestamp,
    /// The ID of the installation that the request asks more access of.
    pub beside: Option<i64>,
    /// The repository a repository admin asks the App for, if the request names one; only
    /// access to that repository fulfils such a request.
    pub repo_id: Option<i64>,
}

impl Entity for InstallationRequest {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.app_id)
    }
    fn references(&self) -> Vec<i64> {
        vec![self.account_id, self.requester_id]
    }
}

pub type InstallationRequests = Rows<InstallationRequest>;

pub(crate) fn register(registry: &mut Registry) {
    registry.handle(
        "apps/list-installation-requests-for-authenticated-app",
        APP,
        list,
    );
}

#[derive(Serialize)]
struct Rendered {
    id: i64,
    node_id: String,
    account: SimpleUser,
    requester: SimpleUser,
    created_at: Timestamp,
}

fn installed(tx: &Tx, app_id: i64, account_id: i64) -> Option<&Installation> {
    tx.table::<Installations>()
        .of(app_id, account_id)
        .map(AsRef::as_ref)
}

/// Whether a write of an installation, from `before` to `after`, gave it more access: all
/// repositories, another repository, or a new or higher permission.
fn grew(before: &Installation, after: &Installation) -> bool {
    let repos = |i: &Installation| i.repo_ids.iter().copied().collect::<BTreeSet<i64>>();
    let all = |i: &Installation| i.repository_selection == RepositorySelection::All;
    (all(after) && !all(before))
        || (!all(after) && !all(before) && !repos(after).is_subset(&repos(before)))
        || after.permissions.iter().any(|(name, level)| {
            let held = before
                .permissions
                .get(name)
                .max(before.permissions.get(hubdouble_auth::other_name(name)))
                .copied();
            let held = if name == "metadata" {
                held.max(Some(Access::Read))
            } else {
                held
            };
            held.is_none_or(|held| held < *level)
        })
}

/// Fulfils the requests for more access of an installation that a write from `before` to
/// `after` gave more access, as an owner approves a request by granting it, and the requests
/// for a repository that the installation had or now has, so a later narrowing keeps them gone.
pub(crate) fn granted(tx: &mut TxMut<'_>, before: &Installation, after: &Installation) {
    let grew = grew(before, after);
    let fulfilled: Vec<i64> = tx
        .table::<InstallationRequests>()
        .children(after.app_id)
        .filter(|r| r.account_id == after.account_id)
        .filter(|r| match r.repo_id {
            Some(repo) => covers(before, repo) || covers(after, repo),
            None => grew && r.beside == Some(after.id),
        })
        .map(|r| r.id)
        .collect();
    tx.table_mut::<InstallationRequests>().remove_all(fulfilled);
}

/// Removes the requests of the App on the account that are no longer pending.
pub(crate) fn settle(tx: &mut TxMut<'_>, app_id: i64, account_id: i64) {
    let fulfilled: Vec<i64> = tx
        .table::<InstallationRequests>()
        .children(app_id)
        .filter(|r| r.account_id == account_id && !pending(tx, r))
        .map(|r| r.id)
        .collect();
    tx.table_mut::<InstallationRequests>().remove_all(fulfilled);
}

fn covers(installation: &Installation, repo: i64) -> bool {
    installation.repository_selection == RepositorySelection::All
        || installation.repo_ids.contains(&repo)
}

pub(crate) fn pending(tx: &Tx, request: &InstallationRequest) -> bool {
    let Some(now) = installed(tx, request.app_id, request.account_id) else {
        return true;
    };
    match (request.repo_id, request.beside) {
        (Some(repo), _) => !covers(now, repo),
        (None, None) => false,
        (None, Some(then)) => then == now.id,
    }
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let app_id = app(ctx)?.id;
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let requests: Vec<&InstallationRequest> = tx
        .table::<InstallationRequests>()
        .children(app_id)
        .filter(|r| pending(tx, r))
        .map(AsRef::as_ref)
        .collect();
    let urls = ctx.urls();
    ctx.page(&requests, |r| Rendered {
        id: r.id,
        node_id: node_id::entity(NODE_PREFIX, r.id),
        account: SimpleUser::new(urls, accounts.author(r.account_id)),
        requester: SimpleUser::new(urls, accounts.author(r.requester_id)),
        created_at: r.created_at,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Seed {
    #[serde(default)]
    id: Option<i64>,
    app: Value,
    account: String,
    requester: String,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    created_at: Option<Timestamp>,
}

pub(crate) fn seed(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: Seed = serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let app_id = seeded_app(&ctx.tx, &s.app)?.id;
    let accounts = ctx.tx.table::<Accounts>();
    let account = accounts
        .by_login(&s.account)
        .filter(|a| a.kind == AccountKind::Organization)
        .ok_or_else(|| ApiError::unprocessable("No such organization"))?
        .id;
    let requester = accounts
        .by_login(&s.requester)
        .filter(|a| a.kind == AccountKind::User)
        .ok_or_else(|| ApiError::unprocessable("No such user"))?
        .id;
    let membership = ctx
        .tx
        .table::<Memberships>()
        .of(account, requester)
        .filter(|m| m.state == MembershipState::Active);
    if membership.is_some_and(|m| m.role == OrgRole::Admin) {
        return Err(ApiError::unprocessable(
            "The requester is an owner of the organization, who installs the App instead",
        ));
    }
    let member = membership.is_some();
    let collaborator = ctx
        .tx
        .table::<Repos>()
        .collaborating(requester)
        .any(|repo| repo.owner_id == account);
    if !member && !collaborator {
        return Err(ApiError::unprocessable(
            "The requester is neither a member nor an outside collaborator of the organization",
        ));
    }
    let repo_id = s
        .repository
        .map(|name| {
            ctx.tx
                .table::<Repos>()
                .by_name(account, &name)
                .map(|repo| repo.id)
                .ok_or_else(|| ApiError::unprocessable("No such repository of the organization"))
        })
        .transpose()?;
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    let created_at = s.created_at.unwrap_or_else(|| ctx.clock.now());
    let current = installed(&ctx.tx, app_id, account);
    if let (Some(repo), Some(installation)) = (repo_id, current)
        && covers(installation, repo)
    {
        return Err(ApiError::unprocessable(
            "The installation already has access to the repository",
        ));
    }
    let beside = current.map(|i| i.id);
    ctx.tx
        .table_mut::<InstallationRequests>()
        .insert(InstallationRequest {
            id,
            app_id,
            account_id: account,
            requester_id: requester,
            created_at,
            beside,
            repo_id,
        })?;
    Ok(())
}
