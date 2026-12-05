use http::Method;
use hubdouble_admin::{Admin, SeedCtx};
use hubdouble_hooks::{HooksError, Injection};
use hubdouble_model::{Account, AccountKind, ApiError, MembershipState, OrgRole, Timestamp};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::Params;
use hubdouble_store::{Accounts, Apps, Memberships, Tx, TxMut};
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
    if s.price_model == PriceModel::Free
        && (s.has_free_trial || s.monthly_price_in_cents != 0 || s.yearly_price_in_cents != 0)
    {
        return Err(ApiError::unprocessable(
            "A free plan has no price and no free trial",
        ));
    }
    if s.price_model == PriceModel::PerUnit && s.unit_name.as_deref().is_none_or(str::is_empty) {
        return Err(ApiError::unprocessable("A per-unit plan names its unit"));
    }
    if !matches!(s.state.as_str(), "published" | "draft") {
        return Err(ApiError::unprocessable("state must be published or draft"));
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
    #[serde(default)]
    pending: Option<PendingSeed>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingSeed {
    plan: i64,
    #[serde(default)]
    unit_count: Option<i64>,
    #[serde(default)]
    billing_cycle: Option<String>,
    #[serde(default)]
    effective_date: Option<Timestamp>,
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
        .filter(|p| p.app_id == app_id && p.state == "published")
        .map(|p| Plan::clone(p))
        .ok_or_else(|| ApiError::unprocessable("No such published plan of the App's listing"))
}

const FREE_TRIAL_SECONDS: i64 = 14 * 86_400;

fn trial_end(on_trial: bool, given: Option<Timestamp>, now: Timestamp) -> Option<Timestamp> {
    on_trial.then(|| given.unwrap_or_else(|| now.plus_seconds(FREE_TRIAL_SECONDS)))
}

#[derive(Clone, Copy)]
struct Rules {
    has_trial: bool,
    scheduled: bool,
    shared: Option<i64>,
    shared_date: Option<Timestamp>,
    became_paid: bool,
}

fn applied(
    before: &Purchase,
    input: &Change,
    mut next: Purchase,
    rules: &Rules,
    now: Timestamp,
) -> Result<Purchase, ApiError> {
    let Rules {
        has_trial,
        scheduled,
        shared,
        shared_date,
        became_paid,
    } = *rules;
    next.on_free_trial = input
        .on_free_trial
        .unwrap_or(before.on_free_trial && !scheduled && has_trial);
    if next.on_free_trial && !has_trial {
        return Err(no_trial());
    }
    next.free_trial_ends_on = trial_end(
        next.on_free_trial,
        input
            .free_trial_ends_on
            .or(before.free_trial_ends_on.filter(|_| before.on_free_trial)),
        now,
    );
    let follows_trial =
        next.on_free_trial && (!before.on_free_trial || input.free_trial_ends_on.is_some());
    next.next_billing_date = match (input.next_billing_date, before.next_billing_date) {
        (Some(date), _) => {
            next.billing_day = day_of(date);
            Some(date)
        }
        (None, _) if follows_trial => {
            next.billing_day = shared
                .or(next.free_trial_ends_on.map(day_of))
                .unwrap_or(next.billing_day);
            next.free_trial_ends_on
        }
        (None, Some(date))
            if before.on_free_trial
                && !next.on_free_trial
                && date > now
                && before.free_trial_ends_on.is_some_and(|end| end > now) =>
        {
            next.billing_day = shared.unwrap_or_else(|| day_of(now));
            match shared_date {
                Some(date) => Some(date),
                None => Some(first_bill(now, next.billing_day, &next.billing_cycle)?),
            }
        }
        (None, _) if became_paid => {
            next.billing_day = shared.unwrap_or_else(|| day_of(now));
            match shared_date {
                Some(date) => Some(date),
                None => Some(first_bill(now, next.billing_day, &next.billing_cycle)?),
            }
        }
        (None, _) if !next.on_free_trial && next.billing_cycle != before.billing_cycle => {
            next.billing_day = shared.unwrap_or(next.billing_day);
            match shared_date {
                Some(date) => Some(date),
                None => Some(first_bill(now, next.billing_day, &next.billing_cycle)?),
            }
        }
        (None, Some(date)) if date <= now => {
            if shared_date.is_some() || before.on_free_trial && !next.on_free_trial {
                next.billing_day = shared.unwrap_or(next.billing_day);
            }
            match shared_date {
                Some(shared) => Some(shared),
                None => Some(bill_after(
                    date,
                    next.billing_day,
                    now,
                    &next.billing_cycle,
                )?),
            }
        }
        (None, other) => other,
    };
    Ok(next)
}

fn account_billing(tx: &Tx, account_id: i64, except: Option<i64>, cycle: &str) -> Option<Purchase> {
    let plans = tx.table::<Plans>();
    let billed: Vec<&Purchase> = tx
        .table::<Purchases>()
        .referring(account_id)
        .map(AsRef::as_ref)
        .filter(|p| Some(p.id) != except && !p.on_free_trial)
        .filter(|p| {
            plans
                .get(p.plan_id)
                .is_some_and(|plan| plan.price_model != PriceModel::Free)
        })
        .collect();
    billed
        .iter()
        .find(|p| p.billing_cycle == cycle)
        .or_else(|| billed.first())
        .map(|p| Purchase::clone(p))
}

fn rules_for(
    tx: &Tx,
    before: &Purchase,
    plan_id: i64,
    cycle: &str,
    has_trial: bool,
    scheduled: bool,
    now: Timestamp,
) -> Result<Rules, ApiError> {
    let shared = (!is_free(tx, plan_id))
        .then(|| account_billing(tx, before.account_id, Some(before.id), cycle))
        .flatten();
    let shared_date = shared
        .as_ref()
        .filter(|p| p.billing_cycle == cycle)
        .map(|p| shared_next(p, cycle, now))
        .transpose()?;
    Ok(Rules {
        has_trial,
        scheduled,
        shared: shared.map(|p| p.billing_day),
        shared_date,
        became_paid: is_free(tx, before.plan_id) && !is_free(tx, plan_id),
    })
}

/// The next date the account bills on for a purchase of `cycle`: the date of the account's
/// paid purchase of the same cycle, else the next date on its billing day that the cycle
/// reaches from the purchase's month.
fn shared_next(shared: &Purchase, cycle: &str, now: Timestamp) -> Result<Timestamp, ApiError> {
    match shared.next_billing_date {
        Some(date) if shared.billing_cycle == cycle && date > now => Ok(date),
        Some(date) if shared.billing_cycle == cycle => {
            bill_after(date, shared.billing_day, now, cycle)
        }
        _ => first_bill(now, shared.billing_day, cycle),
    }
}

fn first_bill(now: Timestamp, day: i64, cycle: &str) -> Result<Timestamp, ApiError> {
    bill_after(now, day, now, cycle)
}

fn bill_after(
    from: Timestamp,
    day: i64,
    now: Timestamp,
    cycle: &str,
) -> Result<Timestamp, ApiError> {
    let after = if cycle == "yearly" {
        next_billing(from, day, Timestamp(i64::MIN), cycle)?.max(now)
    } else {
        now
    };
    next_billing(from, day, after, cycle)
}

fn scheduled_for(
    before: &Purchase,
    given: Option<Timestamp>,
    now: Timestamp,
) -> Result<Timestamp, ApiError> {
    Ok(match (given, before.next_billing_date) {
        (None, Some(date)) if date <= now => {
            bill_after(date, before.billing_day, now, &before.billing_cycle)?
        }
        (Some(date), _) | (None, Some(date)) => date,
        (None, None) => now,
    })
}

fn is_free(tx: &Tx, plan_id: i64) -> bool {
    tx.table::<Plans>()
        .get(plan_id)
        .is_none_or(|plan| plan.price_model == PriceModel::Free)
}

fn day_of(date: Timestamp) -> i64 {
    hubdouble_model::civil_from_days(date.0.div_euclid(86_400)).2
}

fn no_trial() -> ApiError {
    ApiError::unprocessable("The plan has no free trial")
}

fn days_in(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn next_billing(
    from: Timestamp,
    day: i64,
    now: Timestamp,
    cycle: &str,
) -> Result<Timestamp, ApiError> {
    let (start_year, start_month, _) = hubdouble_model::civil_from_days(from.0.div_euclid(86_400));
    let step = if cycle == "yearly" { 12 } else { 1 };
    let mut months = start_year * 12 + start_month - 1 - step;
    loop {
        months += step;
        let (year, month) = (months.div_euclid(12), months.rem_euclid(12) + 1);
        let day = day.min(days_in(year, month));
        let date = Timestamp::parse(&format!("{year:04}-{month:02}-{day:02}T00:00:00Z"))
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if date > now {
            return Ok(date);
        }
    }
}

fn sender(
    tx: &Tx,
    login: Option<&str>,
    account_id: i64,
    buyer: Option<i64>,
) -> Result<i64, ApiError> {
    match login {
        Some(login) => tx
            .table::<Accounts>()
            .by_login(login)
            .filter(|a| a.kind == AccountKind::User)
            .map(|a| a.id)
            .ok_or_else(|| ApiError::unprocessable("No such user")),
        None => Ok(billing_user(tx, account_id, buyer)),
    }
}

/// The user who acts for an account: the user itself, or an organization's first admin, else
/// the user who ordered the purchase, else GitHub's `ghost`, as a sender is always a user.
fn billing_user(tx: &Tx, account_id: i64, buyer: Option<i64>) -> i64 {
    let accounts = tx.table::<Accounts>();
    let user = |id: i64| {
        accounts
            .get(id)
            .is_some_and(|a| a.kind == AccountKind::User)
    };
    if user(account_id) {
        return account_id;
    }
    tx.table::<Memberships>()
        .children(account_id)
        .find(|m| m.role == OrgRole::Admin && m.state == MembershipState::Active)
        .map(|m| m.user_id)
        .or(buyer.filter(|id| user(*id)))
        .unwrap_or(Account::ghost().id)
}

fn purchase_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: PurchaseSeed = decode(v)?;
    let app_id = seeded_app(&ctx.tx, &s.app)?.id;
    let account_id = holder(&ctx.tx, &s.account)?.id;
    let plan = plan_of(&ctx.tx, app_id, s.plan)?;
    let per_unit = plan.price_model == PriceModel::PerUnit;
    if s.on_free_trial && !plan.has_free_trial {
        return Err(no_trial());
    }
    let sender_id = sender(&ctx.tx, s.sender.as_deref(), account_id, None)?;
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
    if per_unit && s.unit_count.is_none_or(|count| count < 1) {
        return Err(ApiError::unprocessable(
            "A per-unit plan needs a unit_count of at least 1",
        ));
    }
    let now = ctx.clock.now();
    let free_trial_ends_on = trial_end(s.on_free_trial, s.free_trial_ends_on, now);
    let shared = (plan.price_model != PriceModel::Free)
        .then(|| account_billing(&ctx.tx, account_id, None, &billing_cycle))
        .flatten();
    let next_billing_date = match (s.next_billing_date, free_trial_ends_on, &shared) {
        (Some(date), _, _) => date,
        (None, Some(end), _) if s.on_free_trial => end,
        (None, _, Some(shared)) => shared_next(shared, &billing_cycle, now)?,
        (None, _, None) => next_billing(now, day_of(now), now, &billing_cycle)?,
    };
    let billing_day = match (s.next_billing_date, s.on_free_trial, &shared) {
        (None, _, Some(shared)) => shared.billing_day,
        (None, false, None) => day_of(now),
        _ => day_of(next_billing_date),
    };
    let pending = match s.pending {
        Some(p) => {
            let coming_per_unit =
                plan_of(&ctx.tx, app_id, p.plan)?.price_model == PriceModel::PerUnit;
            if coming_per_unit && p.unit_count.is_none_or(|count| count < 1) {
                return Err(ApiError::unprocessable(
                    "A per-unit plan needs a unit_count of at least 1",
                ));
            }
            let unit_count = p.unit_count.filter(|_| coming_per_unit);
            let coming_cycle = cycle(p.billing_cycle)?;
            changes(
                (s.plan, s.unit_count.filter(|_| per_unit), &billing_cycle),
                (p.plan, unit_count, coming_cycle.as_deref()),
            )?;
            Some(PendingChange {
                id: ctx.tx.next_id(),
                plan_id: p.plan,
                unit_count,
                billing_cycle: coming_cycle,
                effective_date: p.effective_date.unwrap_or(next_billing_date),
            })
        }
        None => None,
    };
    let purchase = Purchase {
        id: ctx.tx.next_id(),
        app_id,
        account_id,
        plan_id: s.plan,
        billing_cycle,
        unit_count: s.unit_count.filter(|_| per_unit),
        on_free_trial: s.on_free_trial,
        free_trial_ends_on,
        next_billing_date: Some(next_billing_date),
        buyer_id: sender_id,
        billing_day,
        created_at: now,
        updated_at: now,
        pending,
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
    let apps = tx.table::<Apps>();
    let app_id = app
        .parse::<i64>()
        .ok()
        .and_then(|id| apps.get(id))
        .or_else(|| apps.by_slug(app))
        .ok_or_else(ApiError::not_found)?
        .id;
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

struct Coming {
    plan_id: i64,
    unit_count: Option<i64>,
    billing_cycle: Option<String>,
    effective_date: Option<Timestamp>,
}

fn schedule(
    tx: &mut TxMut<'_>,
    before: &Purchase,
    coming: Coming,
    sender_id: i64,
    previous: Value,
    now: Timestamp,
) -> Result<Value, ApiError> {
    let Coming {
        plan_id,
        unit_count,
        billing_cycle,
        effective_date,
    } = coming;
    changes(
        (before.plan_id, before.unit_count, &before.billing_cycle),
        (plan_id, unit_count, billing_cycle.as_deref()),
    )?;
    let effective_date = scheduled_for(before, effective_date, now)?;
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
    let upcoming = Purchase {
        billing_cycle: billing_cycle.unwrap_or_else(|| before.billing_cycle.clone()),
        on_free_trial: false,
        free_trial_ends_on: None,
        next_billing_date: Some(effective_date),
        ..next.clone()
    };
    let upcoming = hook_purchase(tx, &upcoming, plan_id, unit_count)?;
    send(
        tx,
        &next,
        sender_id,
        "pending_change",
        effective_date,
        upcoming,
        Some(previous),
    )?;
    Ok(json!({ "id": next.id }))
}

fn changes(
    (plan, units, cycle): (i64, Option<i64>, &str),
    (coming_plan, coming_units, coming_cycle): (i64, Option<i64>, Option<&str>),
) -> Result<(), ApiError> {
    if plan == coming_plan && units == coming_units && coming_cycle.is_none_or(|c| c == cycle) {
        return Err(ApiError::unprocessable(
            "A pending change must change the plan, the seats or the billing cycle",
        ));
    }
    Ok(())
}

fn check_change(input: &Change) -> Result<(), ApiError> {
    let other = input.on_free_trial.is_some()
        || input.free_trial_ends_on.is_some()
        || input.next_billing_date.is_some();
    if input.pending && other || !input.pending && input.effective_date.is_some() {
        return Err(ApiError::unprocessable(
            "A pending change takes a plan, a unit count, a billing cycle and an effective date only",
        ));
    }
    Ok(())
}

fn change(
    tx: &mut TxMut<'_>,
    params: &Params,
    now: Timestamp,
    mut input: Change,
) -> Result<Value, ApiError> {
    let before = find(tx, params)?;
    let sender_id = sender(
        tx,
        input.sender.as_deref(),
        before.account_id,
        Some(before.buyer_id),
    )?;
    let billing_cycle = cycle(input.billing_cycle.take())?;
    check_change(&input)?;
    let due = before
        .pending
        .as_ref()
        .filter(|change| !input.pending && input.plan.is_none_or(|plan| plan == change.plan_id));
    let plan_id = input
        .plan
        .or(due.map(|change| change.plan_id))
        .unwrap_or(before.plan_id);
    let plan = plan_of(tx, before.app_id, plan_id)?;
    let (per_unit, has_trial) = (plan.price_model == PriceModel::PerUnit, plan.has_free_trial);
    let unit_count = input
        .unit_count
        .or(due.and_then(|change| change.unit_count))
        .or(before.unit_count)
        .filter(|_| per_unit);
    if per_unit && unit_count.is_none_or(|count| count < 1) {
        return Err(ApiError::unprocessable(
            "A per-unit plan needs a unit_count of at least 1",
        ));
    }
    let billing_cycle = billing_cycle.or(due.and_then(|change| change.billing_cycle.clone()));
    let previous = hook_purchase(tx, &before, before.plan_id, before.unit_count)?;
    if input.pending {
        let coming = Coming {
            plan_id,
            unit_count,
            billing_cycle,
            effective_date: input.effective_date,
        };
        return schedule(tx, &before, coming, sender_id, previous, now);
    }
    let next_cycle = billing_cycle.unwrap_or_else(|| before.billing_cycle.clone());
    let rules = rules_for(
        tx,
        &before,
        plan_id,
        &next_cycle,
        has_trial,
        due.is_some(),
        now,
    )?;
    let next = applied(
        &before,
        &input,
        Purchase {
            plan_id,
            unit_count,
            billing_cycle: next_cycle,
            pending: None,
            updated_at: now,
            ..before.clone()
        },
        &rules,
        now,
    )?;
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
    let units = purchase.unit_count.or(Some(0));
    let current = hook_purchase(tx, &purchase, purchase.plan_id, units)?;
    tx.table_mut::<Purchases>().remove(purchase.id);
    send(
        tx,
        &purchase,
        billing_user(tx, purchase.account_id, Some(purchase.buyer_id)),
        "cancelled",
        now,
        current,
        None,
    )
}

fn cancel_pending(tx: &mut TxMut<'_>, params: &Params, now: Timestamp) -> Result<(), ApiError> {
    let purchase = find(tx, params)?;
    let change = purchase.pending.clone().ok_or_else(ApiError::not_found)?;
    let next = Purchase {
        pending: None,
        updated_at: now,
        ..purchase.clone()
    };
    tx.table_mut::<Purchases>().replace(next.clone())?;
    let current = hook_purchase(tx, &next, next.plan_id, next.unit_count)?;
    send(
        tx,
        &next,
        billing_user(tx, next.account_id, Some(next.buyer_id)),
        "pending_change_cancelled",
        change.effective_date,
        current,
        None,
    )
}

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
            "organization_billing_email": account
                .email
                .clone()
                .filter(|_| organization)
                .unwrap_or_default(),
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

fn send(
    tx: &mut TxMut<'_>,
    purchase: &Purchase,
    sender_id: i64,
    action: &str,
    effective_date: Timestamp,
    current: Value,
    previous: Option<Value>,
) -> Result<(), ApiError> {
    let sender = tx.table::<Accounts>().author(sender_id);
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
