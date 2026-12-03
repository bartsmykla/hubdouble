use hubdouble_admin::SeedCtx;
use hubdouble_model::{AccountKind, ApiError, MembershipState, Timestamp, node_id};
use hubdouble_render::SimpleUser;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Installations, Memberships, Repos, Rows, Tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{APP, app, seeded_app};

const NODE_PREFIX: &str = "IR";

/// A request of a user to install an App on an account, which only GitHub's web flow makes.
/// It is pending while the App has no installation on the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationRequest {
    pub id: i64,
    pub app_id: i64,
    pub account_id: i64,
    pub requester_id: i64,
    pub created_at: Timestamp,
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

fn pending(tx: &Tx, request: &InstallationRequest) -> bool {
    !tx.table::<Installations>()
        .children(request.app_id)
        .any(|i| {
            i.account_id == request.account_id
                && (i.created_at, i.id) > (request.created_at, request.id)
        })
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
    let member = ctx
        .tx
        .table::<Memberships>()
        .of(account, requester)
        .is_some_and(|m| m.state == MembershipState::Active);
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
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    let created_at = s.created_at.unwrap_or_else(|| ctx.clock.now());
    ctx.tx
        .table_mut::<InstallationRequests>()
        .insert(InstallationRequest {
            id,
            app_id,
            account_id: account,
            requester_id: requester,
            created_at,
        })?;
    Ok(())
}
