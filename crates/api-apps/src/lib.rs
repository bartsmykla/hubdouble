mod admin;
mod authorizations;
mod deliveries;
mod events;
mod graphql;
mod hook_config;
mod installation_requests;
mod installations;
mod manifests;
mod marketplace;
mod marketplace_admin;
mod user_installations;

use hubdouble_admin::Registrar;
use hubdouble_auth::Actor;
use hubdouble_hooks::AppHookConfigs;
use hubdouble_model::{ApiError, App, Requirement, Scope};
use hubdouble_render::Integration;
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Apps, Deleted, Installations, Tx, TxMut};
use serde_json::Value;

pub use crate::installation_requests::{InstallationRequest, InstallationRequests};
pub use crate::manifests::{Manifest, Manifests};
pub use crate::marketplace::{PendingChange, Plan, Plans, PriceModel, Purchase, Purchases};

pub use deliveries::{DeliveryLog, get_delivery, list_deliveries, redeliver_delivery};

const APP: Requirement = Requirement {
    scope: Scope::App,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};

pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<AppHookConfigs>()
        .register_table::<Manifests>()
        .register_table::<InstallationRequests>()
        .register_table::<Plans>()
        .register_table::<Purchases>()
        .on_delete(forget);
    r.rest.handle("apps/get-authenticated", APP, authenticated);
    r.rest
        .handle("apps/get-by-slug", Requirement::public(), by_slug);
    installations::register(r.rest);
    user_installations::register(r.rest);
    authorizations::register(r.rest);
    deliveries::register(r.rest);
    hook_config::register(r.rest);
    manifests::register(r.rest);
    installation_requests::register(r.rest);
    marketplace::register(r.rest);
    graphql::register(r.gql);
    admin::register(r.admin);
    r.admin.kind("app_manifest", manifests::seed);
    r.admin
        .kind("installation_request", installation_requests::seed);
    marketplace_admin::register(r.admin);
}

pub(crate) fn forget_app(tx: &mut TxMut<'_>, app_id: i64) {
    tx.table_mut::<AppHookConfigs>().remove(app_id);
    tx.table_mut::<InstallationRequests>()
        .remove_children(app_id);
    tx.table_mut::<Plans>().remove_children(app_id);
    tx.table_mut::<Purchases>().remove_children(app_id);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let account = match deleted {
        Deleted::Account(account) => account,
        Deleted::Installation(installation) => {
            let (app, account) = (installation.app_id, installation.account_id);
            let fulfilled: Vec<i64> = tx
                .table::<InstallationRequests>()
                .children(app)
                .filter(|r| {
                    r.account_id == account
                        && (r.created_at, r.id) < (installation.created_at, installation.id)
                })
                .map(|r| r.id)
                .collect();
            tx.table_mut::<InstallationRequests>().remove_all(fulfilled);
            return Ok(());
        }
        Deleted::Repo(_) | Deleted::Team(_) | Deleted::Environment(_) => return Ok(()),
    };
    let id = account.id;
    let apps: Vec<i64> = tx.table::<Apps>().children(id).map(|a| a.id).collect();
    for app in apps {
        forget_app(tx, app);
    }
    tx.table_mut::<Manifests>().remove_children(id);
    let purchases: Vec<i64> = tx
        .table::<Purchases>()
        .referring(id)
        .map(|p| p.id)
        .collect();
    tx.table_mut::<Purchases>().remove_all(purchases);
    let requests: Vec<i64> = tx
        .table::<InstallationRequests>()
        .referring(id)
        .map(|r| r.id)
        .collect();
    tx.table_mut::<InstallationRequests>().remove_all(requests);
    Ok(())
}

pub(crate) fn web_url(url: &str) -> bool {
    url.parse::<http::Uri>().is_ok_and(|u| {
        matches!(u.scheme_str(), Some("http" | "https")) && u.host().is_some_and(|h| !h.is_empty())
    })
}

pub(crate) fn seeded_app<'a>(tx: &'a Tx, app: &Value) -> Result<&'a App, ApiError> {
    let apps = tx.table::<Apps>();
    match app {
        Value::Number(id) => id.as_i64().and_then(|id| apps.get(id)),
        Value::String(slug) => apps.by_slug(slug),
        _ => None,
    }
    .map(AsRef::as_ref)
    .ok_or_else(|| ApiError::unprocessable("No such App"))
}

fn app<'a>(ctx: &'a Ctx<'_>) -> Result<&'a App, ApiError> {
    match ctx.actor() {
        Actor::App { app } => Ok(app),
        _ => Err(ApiError::unauthorized()),
    }
}

fn authenticated(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let app = app(ctx)?;
    let mut answer = integration(ctx, app)?;
    let count = ctx.tx().table::<Installations>().children(app.id).count();
    answer.installations_count = i64::try_from(count).ok();
    Reply::json(&answer)
}

fn by_slug(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let app = ctx
        .tx()
        .table::<Apps>()
        .by_slug(ctx.param("app_slug")?)
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&integration(ctx, app)?)
}

fn integration(ctx: &Ctx<'_>, app: &App) -> Result<Integration, ApiError> {
    let owner = ctx
        .tx()
        .table::<Accounts>()
        .get(app.owner_id)
        .ok_or_else(ApiError::not_found)?;
    Ok(Integration::new(ctx.urls(), app, owner))
}
