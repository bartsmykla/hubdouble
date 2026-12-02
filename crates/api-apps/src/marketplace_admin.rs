use http::Method;
use hubdouble_admin::{Admin, SeedCtx};
use hubdouble_hooks::{HooksError, Injection};
use hubdouble_model::{Account, AccountKind, ApiError, MembershipState, OrgRole, Timestamp};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::Params;
use hubdouble_store::{Accounts, Memberships, Tx, TxMut};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::admin::{delete_at as delete, patch};
use crate::marketplace::{
    PendingChange, Plan, Plans, PriceModel, Purchase, Purchases, purchase_key,
};
use crate::seeded_app;

pub(crate) fn register(admin: &mut Admin) {
    admin.kind("marketplace_plan", plan_kind);
    admin.kind("marketplace_purchase", purchase_kind);
    admin.route(
        Method::PATCH,
        "/marketplace_purchase/{app}/{account}",
        patch(change),
    );
    admin.route(
        Method::DELETE,
        "/marketplace_purchase/{app}/{account}",
        delete(cancel),
    );
    admin.route(
        Method::DELETE,
        "/marketplace_purchase/{app}/{account}/pending_change",
        delete(cancel_pending),
    );
}

fn decode<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, ApiError> {
    serde_json::from_value(v).map_err(|e| ApiError::unprocessable(e.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanSeed {
    #[serde(default)]
    id: Option<i64>,
    app: Value,
    #[serde(default)]
    number: Option<i64>,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    monthly_price_in_cents: i64,
    #[serde(default)]
    yearly_price_in_cents: i64,
    price_model: PriceModel,
    #[serde(default)]
    has_free_trial: bool,
    #[serde(default)]
    unit_name: Option<String>,
    #[serde(default = "published")]
    state: String,
    #[serde(default)]
    bullets: Vec<String>,
}

fn published() -> String {
    "published".to_owned()
}

fn plan_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: PlanSeed = decode(v)?;
    let app_id = seeded_app(&ctx.tx, &s.app)?.id;
    if s.monthly_price_in_cents < 0 || s.yearly_price_in_cents < 0 {
        return Err(ApiError::unprocessable("A price must not be negative"));
    }
    let plans = ctx.tx.table::<Plans>();
    let number = match s.number {
        Some(n) if plans.children(app_id).any(|p| p.number == n) => {
            return Err(ApiError::unprocessable(
                "The listing has a plan of this number",
            ));
        }
        Some(n) => n,
        None => plans
            .children(app_id)
            .map(|p| p.number)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| ApiError::unprocessable("The listing has no free plan number"))?,
    };
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    ctx.tx.table_mut::<Plans>().insert(Plan {
        id,
        app_id,
        number,
        name: s.name,
        description: s.description,
        monthly_price_in_cents: s.monthly_price_in_cents,
        yearly_price_in_cents: s.yearly_price_in_cents,
        price_model: s.price_model,
        has_free_trial: s.has_free_trial,
        unit_name: s.unit_name,
        state: s.state,
        bullets: s.bullets,
    })?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PurchaseSeed {
    app: Value,
    account: String,
    plan: i64,
    #[serde(default)]
    billing_cycle: Option<String>,
    #[serde(default)]
    unit_count: Option<i64>,
    #[serde(default)]
    on_free_trial: bool,
    #[serde(default)]
    free_trial_ends_on: Option<Timestamp>,
    #[serde(default)]
    next_billing_date: Option<Timestamp>,
    #[serde(default)]
    sender: Option<String>,
}

fn cycle(value: Option<String>) -> Result<Option<String>, ApiError> {
    match value.as_deref() {
        None | Some("monthly" | "yearly") => Ok(value),
        Some(_) => Err(ApiError::unprocessable(
            "billing_cycle must be monthly or yearly",
        )),
    }
}

fn holder<'t>(tx: &'t Tx, login: &str) -> Result<&'t Account, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Bot)
        .map(AsRef::as_ref)
        .ok_or_else(|| ApiError::unprocessable("No such account"))
}

fn plan_of(tx: &Tx, app_id: i64, plan_id: i64) -> Result<Plan, ApiError> {
    tx.table::<Plans>()
        .get(plan_id)
        .filter(|p| p.app_id == app_id)
        .map(|p| Plan::clone(p))
        .ok_or_else(|| ApiError::unprocessable("No such plan of the App's listing"))
}

/// The first day of the next month, or of that month a year later for a yearly cycle, as
/// GitHub's stub purchases bill on 2027-01-01 when read on 2026-12-02.
fn next_billing(now: Timestamp, cycle: &str) -> Result<Timestamp, ApiError> {
    let (year, month, _) = hubdouble_model::civil_from_days(now.0.div_euclid(86_400));
    let (year, month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let year = if cycle == "yearly" { year + 1 } else { year };
    Timestamp::parse(&format!("{year:04}-{month:02}-01T00:00:00Z"))
        .map_err(|e| ApiError::internal(e.to_string()))
}

fn sender(tx: &Tx, login: Option<&str>, account_id: i64) -> Result<i64, ApiError> {
    match login {
        Some(login) => tx
            .table::<Accounts>()
            .by_login(login)
            .filter(|a| a.kind == AccountKind::User)
            .map(|a| a.id)
            .ok_or_else(|| ApiError::unprocessable("No such user")),
        None => Ok(billing_user(tx, account_id)),
    }
}

/// The user who acts for an account's purchase: the user, or an organization's first admin,
/// since a webhook's `sender` is a user. An organization without an admin falls back to itself.
fn billing_user(tx: &Tx, account_id: i64) -> i64 {
    tx.table::<Memberships>()
        .children(account_id)
        .find(|m| m.role == OrgRole::Admin && m.state == MembershipState::Active)
        .map_or(account_id, |m| m.user_id)
}

fn purchase_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: PurchaseSeed = decode(v)?;
    let app_id = seeded_app(&ctx.tx, &s.app)?.id;
    let account_id = holder(&ctx.tx, &s.account)?.id;
    plan_of(&ctx.tx, app_id, s.plan)?;
    let sender_id = sender(&ctx.tx, s.sender.as_deref(), account_id)?;
    let billing_cycle = cycle(s.billing_cycle)?.unwrap_or_else(|| "monthly".to_owned());
    if ctx
        .tx
        .table::<Purchases>()
        .by_key(&purchase_key(app_id, account_id))
        .is_some()
    {
        return Err(ApiError::unprocessable(
            "The account already bought a plan of this listing",
        ));
    }
    let now = ctx.clock.now();
    let next_billing_date = match s.next_billing_date {
        Some(date) => date,
        None => next_billing(now, &billing_cycle)?,
    };
    let purchase = Purchase {
        id: ctx.tx.next_id(),
        app_id,
        account_id,
        plan_id: s.plan,
        billing_cycle,
        unit_count: s.unit_count,
        on_free_trial: s.on_free_trial,
        free_trial_ends_on: s.free_trial_ends_on,
        next_billing_date: Some(next_billing_date),
        created_at: now,
        updated_at: now,
        pending: None,
    };
    ctx.tx.table_mut::<Purchases>().insert(purchase.clone())?;
    let current = hook_purchase(&ctx.tx, &purchase, purchase.plan_id, purchase.unit_count)?;
    send(
        &mut ctx.tx,
        &purchase,
        sender_id,
        "purchased",
        now,
        current,
        None,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    #[serde(default)]
    plan: Option<i64>,
    #[serde(default)]
    billing_cycle: Option<String>,
    #[serde(default)]
    unit_count: Option<i64>,
    #[serde(default)]
    on_free_trial: Option<bool>,
    #[serde(default)]
    free_trial_ends_on: Option<Timestamp>,
    #[serde(default)]
    next_billing_date: Option<Timestamp>,
    #[serde(default)]
    pending: bool,
    #[serde(default)]
    effective_date: Option<Timestamp>,
    #[serde(default)]
    sender: Option<String>,
}

fn find(tx: &Tx, params: &Params) -> Result<Purchase, ApiError> {
    let app = params.get("app").ok_or_else(ApiError::not_found)?;
    let app = match app.parse::<i64>() {
        Ok(id) => json!(id),
        Err(_) => json!(app),
    };
    let app_id = seeded_app(tx, &app).map_err(|_| ApiError::not_found())?.id;
    let login = params.get("account").ok_or_else(ApiError::not_found)?;
    let account_id = tx
        .table::<Accounts>()
        .by_login(login)
        .ok_or_else(ApiError::not_found)?
        .id;
    tx.table::<Purchases>()
        .by_key(&purchase_key(app_id, account_id))
        .map(|p| Purchase::clone(p))
        .ok_or_else(ApiError::not_found)
}

fn change(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    input: Change,
) -> Result<Value, ApiError> {
    let before = find(tx, params)?;
    let sender_id = sender(tx, input.sender.as_deref(), before.account_id)?;
    let billing_cycle = cycle(input.billing_cycle)?;
    let other = input.on_free_trial.is_some()
        || input.free_trial_ends_on.is_some()
        || input.next_billing_date.is_some();
    if input.pending && other {
        return Err(ApiError::unprocessable(
            "A pending change takes a plan, a unit count and a billing cycle only",
        ));
    }
    let due = before.pending.as_ref().filter(|_| !input.pending);
    let plan_id = input
        .plan
        .or(due.map(|change| change.plan_id))
        .unwrap_or(before.plan_id);
    plan_of(tx, before.app_id, plan_id)?;
    let unit_count = input
        .unit_count
        .or(due.and_then(|change| change.unit_count))
        .or(before.unit_count);
    let billing_cycle = billing_cycle.or(due.and_then(|change| change.billing_cycle.clone()));
    let previous = hook_purchase(tx, &before, before.plan_id, before.unit_count)?;
    if input.pending {
        let effective_date = input
            .effective_date
            .or(before.next_billing_date)
            .unwrap_or(now);
        let next = Purchase {
            pending: Some(PendingChange {
                id: tx.next_id(),
                plan_id,
                unit_count,
                billing_cycle: billing_cycle.clone(),
                effective_date,
            }),
            updated_at: now,
            ..before.clone()
        };
        tx.table_mut::<Purchases>().replace(next.clone())?;
        let coming = Purchase {
            billing_cycle: billing_cycle.unwrap_or_else(|| before.billing_cycle.clone()),
            ..next.clone()
        };
        let upcoming = hook_purchase(tx, &coming, plan_id, unit_count)?;
        send(
            tx,
            &next,
            sender_id,
            "pending_change",
            effective_date,
            upcoming,
            Some(previous),
        )?;
        return Ok(json!({ "id": next.id }));
    }
    let next = Purchase {
        plan_id,
        unit_count,
        billing_cycle: billing_cycle.unwrap_or_else(|| before.billing_cycle.clone()),
        on_free_trial: input.on_free_trial.unwrap_or(before.on_free_trial),
        free_trial_ends_on: input.free_trial_ends_on.or(before.free_trial_ends_on),
        next_billing_date: input.next_billing_date.or(before.next_billing_date),
        pending: None,
        updated_at: now,
        ..before.clone()
    };
    tx.table_mut::<Purchases>().replace(next.clone())?;
    let current = hook_purchase(tx, &next, next.plan_id, next.unit_count)?;
    send(
        tx,
        &next,
        sender_id,
        "changed",
        now,
        current,
        Some(previous),
    )?;
    Ok(json!({ "id": next.id }))
}

fn cancel(tx: &mut TxMut<'_>, params: &Params, now: Timestamp) -> Result<(), ApiError> {
    let purchase = find(tx, params)?;
    let current = hook_purchase(tx, &purchase, purchase.plan_id, purchase.unit_count)?;
    tx.table_mut::<Purchases>().remove(purchase.id);
    send(
        tx,
        &purchase,
        billing_user(tx, purchase.account_id),
        "cancelled",
        now,
        current,
        None,
    )
}

fn cancel_pending(tx: &mut TxMut<'_>, params: &Params, _now: Timestamp) -> Result<(), ApiError> {
    let purchase = find(tx, params)?;
    let change = purchase.pending.clone().ok_or_else(ApiError::not_found)?;
    let next = Purchase {
        pending: None,
        ..purchase.clone()
    };
    tx.table_mut::<Purchases>().replace(next.clone())?;
    let current = hook_purchase(tx, &next, next.plan_id, next.unit_count)?;
    send(
        tx,
        &next,
        billing_user(tx, next.account_id),
        "pending_change_cancelled",
        change.effective_date,
        current,
        None,
    )
}

/// The `marketplace_purchase` object of the webhook, with `plan_id` and `unit_count` in place
/// of the purchase's own for a pending change.
fn hook_purchase(
    tx: &Tx,
    purchase: &Purchase,
    plan_id: i64,
    unit_count: Option<i64>,
) -> Result<Value, ApiError> {
    let account = tx
        .table::<Accounts>()
        .get(purchase.account_id)
        .ok_or_else(ApiError::not_found)?;
    let plan = tx
        .table::<Plans>()
        .get(plan_id)
        .ok_or_else(ApiError::not_found)?;
    let organization = account.kind == AccountKind::Organization;
    Ok(json!({
        "account": {
            "type": if organization { "Organization" } else { "User" },
            "id": account.id,
            "node_id": account.node_id,
            "login": account.login,
            "organization_billing_email": account.email.clone().unwrap_or_default(),
        },
        "billing_cycle": purchase.billing_cycle,
        "unit_count": unit_count.unwrap_or(1),
        "on_free_trial": purchase.on_free_trial,
        "free_trial_ends_on": purchase.free_trial_ends_on,
        "next_billing_date": purchase.next_billing_date,
        "plan": {
            "id": plan.id,
            "name": plan.name,
            "description": plan.description,
            "monthly_price_in_cents": plan.monthly_price_in_cents,
            "yearly_price_in_cents": plan.yearly_price_in_cents,
            "price_model": plan.price_model,
            "has_free_trial": plan.has_free_trial,
            "unit_name": plan.unit_name,
            "bullets": plan.bullets,
        },
    }))
}

/// Queues the `marketplace_purchase` event to the App's webhook, whatever events the App
/// subscribes to, as GitHub sends it to the listing's webhook. An App without an active webhook
/// gets nothing.
fn send(
    tx: &mut TxMut<'_>,
    purchase: &Purchase,
    sender_id: i64,
    action: &str,
    effective_date: Timestamp,
    current: Value,
    previous: Option<Value>,
) -> Result<(), ApiError> {
    let sender = tx
        .table::<Accounts>()
        .get(sender_id)
        .ok_or_else(ApiError::not_found)?;
    let mut user = serde_json::to_value(SimpleUser::new(&Urls::new(tx.config(), ""), sender))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if let Some(fields) = user.as_object_mut() {
        for field in ["name", "node_id", "user_view_type"] {
            fields.remove(field);
        }
        fields.insert(
            "email".into(),
            json!(sender.email.clone().unwrap_or_default()),
        );
    }
    let mut payload = Map::new();
    payload.insert("sender".into(), user);
    payload.insert("effective_date".into(), json!(effective_date));
    payload.insert("marketplace_purchase".into(), current);
    if let Some(previous) = previous {
        payload.insert("previous_marketplace_purchase".into(), previous);
    }
    let injection = Injection {
        app_id: purchase.app_id,
        installation_id: None,
        repo_id: None,
        sender_id: Some(sender_id),
        event: "marketplace_purchase".to_owned(),
        action: Some(action.to_owned()),
        payload,
    };
    match hubdouble_hooks::inject(tx, injection) {
        Ok(()) | Err(HooksError::NoWebhook(_)) => Ok(()),
        Err(e) => Err(e.into()),
    }
}
