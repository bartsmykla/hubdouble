use std::sync::LazyLock;

use hubdouble_auth::Actor;
use hubdouble_model::{
    Account, AccountKind, ApiError, FieldError, MembershipState, OrgRole, Requirement, Scope,
    Timestamp, TokenKind,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Installations, Memberships, Rows, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{APP, app};

const USER: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PriceModel {
    Free,
    FlatRate,
    PerUnit,
}

/// A plan of an App's GitHub Marketplace listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub id: i64,
    pub app_id: i64,
    pub number: i64,
    pub name: String,
    pub description: String,
    pub monthly_price_in_cents: i64,
    pub yearly_price_in_cents: i64,
    pub price_model: PriceModel,
    pub has_free_trial: bool,
    pub unit_name: Option<String>,
    pub state: String,
    pub bullets: Vec<String>,
}

impl Entity for Plan {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.app_id)
    }
}

pub type Plans = Rows<Plan>;

/// A downgrade or plan change that takes effect at `effective_date`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChange {
    pub id: i64,
    pub plan_id: i64,
    pub unit_count: Option<i64>,
    /// The cycle the change moves to, as a yearly to monthly switch is a downgrade too.
    pub billing_cycle: Option<String>,
    pub effective_date: Timestamp,
}

/// The plan an account bought on an App's listing; one per App and account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Purchase {
    pub id: i64,
    pub app_id: i64,
    pub account_id: i64,
    pub plan_id: i64,
    pub billing_cycle: String,
    pub unit_count: Option<i64>,
    pub on_free_trial: bool,
    pub free_trial_ends_on: Option<Timestamp>,
    pub next_billing_date: Option<Timestamp>,
    /// The user who ordered the plan, who may not administer the account.
    pub buyer_id: i64,
    /// The day of the month bills fall on, at the end of a shorter month.
    pub billing_day: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub pending: Option<PendingChange>,
}

impl Entity for Purchase {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.app_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![purchase_key(self.app_id, self.account_id)]
    }
    fn references(&self) -> Vec<i64> {
        vec![self.account_id]
    }
}

pub(crate) fn purchase_key(app_id: i64, account_id: i64) -> String {
    format!("{app_id}/{account_id}")
}

pub type Purchases = Rows<Purchase>;

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("apps/list-plans", APP, |ctx| plans(ctx, &live(ctx)?));
    registry.handle("apps/list-plans-stubbed", APP, |ctx| {
        plans(ctx, &stub(ctx)?)
    });
    registry.handle("apps/list-accounts-for-plan", APP, |ctx| {
        accounts(ctx, &live(ctx)?)
    });
    registry.handle("apps/list-accounts-for-plan-stubbed", APP, |ctx| {
        accounts(ctx, &stub(ctx)?)
    });
    registry.handle("apps/get-subscription-plan-for-account", APP, |ctx| {
        account(ctx, &live(ctx)?)
    });
    registry.handle(
        "apps/get-subscription-plan-for-account-stubbed",
        APP,
        |ctx| account(ctx, &stub(ctx)?),
    );
    registry.handle("apps/list-subscriptions-for-authenticated-user", USER, mine);
    registry.handle(
        "apps/list-subscriptions-for-authenticated-user-stubbed",
        USER,
        stubbed_mine,
    );
}

/// The account side of a purchase as the Marketplace renders it.
#[derive(Debug, Clone)]
struct Holder {
    id: i64,
    login: String,
    node_id: Option<String>,
    organization: bool,
    email: Option<String>,
    installed: bool,
}

impl Holder {
    fn of(tx: &Tx, app_id: i64, account: &Account) -> Holder {
        Holder {
            id: account.id,
            login: account.login.clone(),
            node_id: Some(account.node_id.clone()),
            organization: account.kind == AccountKind::Organization,
            email: account.email.clone(),
            installed: tx
                .table::<Installations>()
                .children(app_id)
                .any(|i| i.account_id == account.id),
        }
    }

    fn url(&self, urls: &Urls) -> String {
        let kind = if self.organization { "orgs" } else { "users" };
        format!(
            "{}/{kind}/{}",
            urls.api,
            hubdouble_render::escape(&self.login)
        )
    }

    fn kind(&self) -> &'static str {
        if self.organization {
            "Organization"
        } else {
            "User"
        }
    }

    fn rest(&self, urls: &Urls) -> Value {
        let mut out = json!({
            "url": self.url(urls),
            "type": self.kind(),
            "id": self.id,
            "login": self.login,
            "email": self.email,
        });
        if let Some(node_id) = &self.node_id {
            out["node_id"] = json!(node_id);
        }
        if let Some(email) = self.email.as_ref().filter(|_| self.organization) {
            out["organization_billing_email"] = json!(email);
        }
        out
    }
}

enum Listing<'a> {
    Live { tx: &'a Tx, app_id: i64 },
    Stub,
}

impl<'a> Listing<'a> {
    fn stubbed(&self) -> bool {
        matches!(self, Listing::Stub)
    }

    fn plans(&self) -> Vec<&'a Plan> {
        match self {
            Listing::Live { tx, app_id } => tx
                .table::<Plans>()
                .children(*app_id)
                .map(AsRef::as_ref)
                .collect(),
            Listing::Stub => STUB.plans.iter().collect(),
        }
    }

    fn plan(&self, id: i64) -> Option<&'a Plan> {
        match self {
            Listing::Live { tx, app_id } => tx
                .table::<Plans>()
                .get(id)
                .filter(|p| p.app_id == *app_id)
                .map(AsRef::as_ref),
            Listing::Stub => STUB.plans.iter().find(|p| p.id == id),
        }
    }

    fn on_plan(&self, plan_id: i64) -> Vec<&'a Purchase> {
        match self {
            Listing::Live { tx, app_id } => tx
                .table::<Purchases>()
                .children(*app_id)
                .filter(|p| p.plan_id == plan_id)
                .map(AsRef::as_ref)
                .collect(),
            Listing::Stub => STUB
                .purchases
                .iter()
                .map(|(p, _)| p)
                .filter(|p| p.plan_id == plan_id)
                .collect(),
        }
    }

    fn of_account(&self, account_id: i64) -> Option<&'a Purchase> {
        match self {
            Listing::Live { tx, app_id } => tx
                .table::<Purchases>()
                .by_key(&purchase_key(*app_id, account_id))
                .map(AsRef::as_ref),
            Listing::Stub => STUB
                .purchases
                .iter()
                .map(|(p, _)| p)
                .find(|p| p.account_id == account_id),
        }
    }

    fn holder(&self, purchase: &Purchase) -> Option<Holder> {
        match self {
            Listing::Live { tx, app_id } => {
                let account = tx.table::<Accounts>().get(purchase.account_id)?;
                Some(Holder::of(tx, *app_id, account))
            }
            Listing::Stub => STUB
                .purchases
                .iter()
                .find(|(p, _)| p.id == purchase.id)
                .map(|(_, h)| h.clone()),
        }
    }
}

fn live<'a>(ctx: &'a Ctx<'_>) -> Result<Listing<'a>, ApiError> {
    Ok(Listing::Live {
        tx: ctx.tx(),
        app_id: app(ctx)?.id,
    })
}

struct Stub {
    plans: [Plan; 2],
    purchases: [(Purchase, Holder); 2],
}

static STUB: LazyLock<Stub> = LazyLock::new(|| {
    let plan = |id, number, name: &str, description: &str, cents: [i64; 2], model, bullet| Plan {
        id,
        app_id: 0,
        number,
        name: name.to_owned(),
        description: description.to_owned(),
        monthly_price_in_cents: cents[0],
        yearly_price_in_cents: cents[1],
        price_model: model,
        has_free_trial: false,
        unit_name: None,
        state: "published".to_owned(),
        bullets: vec![
            format!("This is the first bullet of the {bullet} plan"),
            format!("This is the second bullet of the {bullet} plan"),
        ],
    };
    let purchase = |id, account_id, plan_id| Purchase {
        id,
        app_id: 0,
        account_id,
        plan_id,
        billing_cycle: "monthly".to_owned(),
        unit_count: None,
        on_free_trial: false,
        free_trial_ends_on: None,
        next_billing_date: Timestamp::parse("2027-01-01T00:00:00Z").ok(),
        buyer_id: account_id,
        billing_day: 1,
        created_at: Timestamp::default(),
        updated_at: Timestamp::parse("2026-11-23T00:00:00Z").unwrap_or_default(),
        pending: None,
    };
    let holder = |id, login: &str, organization, email: &str| Holder {
        id,
        login: login.to_owned(),
        node_id: None,
        organization,
        email: (!organization).then(|| email.to_owned()),
        installed: false,
    };
    let mut github = holder(4, "github", true, "");
    github.email = None;
    Stub {
        plans: [
            plan(
                7,
                1,
                "Free",
                "A free CI solution",
                [0, 0],
                PriceModel::Free,
                "free",
            ),
            plan(
                9,
                3,
                "Pro",
                "A professional-grade CI solution",
                [1099, 11870],
                PriceModel::FlatRate,
                "Pro",
            ),
        ],
        purchases: [
            (purchase(1, 4, 9), github),
            (
                purchase(2, 2, 7),
                holder(2, "test", false, "test@example.com"),
            ),
        ],
    }
});

const STUB_BILLING_EMAIL: &str = "billing@github.com";

fn stub<'a>(ctx: &Ctx<'_>) -> Result<Listing<'a>, ApiError> {
    app(ctx)?;
    Ok(Listing::Stub)
}

fn holder_rest(holder: &Holder, stubbed: bool, urls: &Urls) -> Value {
    let mut out = holder.rest(urls);
    if stubbed && holder.organization {
        out["organization_billing_email"] = json!(STUB_BILLING_EMAIL);
    }
    out
}

#[derive(Serialize)]
struct PlanView<'a> {
    url: String,
    accounts_url: String,
    id: i64,
    number: i64,
    name: &'a str,
    description: &'a str,
    monthly_price_in_cents: i64,
    yearly_price_in_cents: i64,
    price_model: PriceModel,
    has_free_trial: bool,
    unit_name: Option<&'a str>,
    state: &'a str,
    bullets: &'a [String],
}

impl<'a> PlanView<'a> {
    fn new(urls: &Urls, plan: &'a Plan) -> PlanView<'a> {
        let url = format!("{}/marketplace_listing/plans/{}", urls.api, plan.id);
        PlanView {
            accounts_url: format!("{url}/accounts"),
            url,
            id: plan.id,
            number: plan.number,
            name: &plan.name,
            description: &plan.description,
            monthly_price_in_cents: plan.monthly_price_in_cents,
            yearly_price_in_cents: plan.yearly_price_in_cents,
            price_model: plan.price_model,
            has_free_trial: plan.has_free_trial,
            unit_name: plan.unit_name.as_deref(),
            state: &plan.state,
            bullets: &plan.bullets,
        }
    }
}

fn plans(ctx: &Ctx<'_>, listing: &Listing<'_>) -> Result<Reply, ApiError> {
    let plans = listing.plans();
    if plans.is_empty() {
        return Err(ApiError::not_found());
    }
    let urls = ctx.urls();
    ctx.page(&plans, |plan| PlanView::new(urls, plan))
}

fn purchase_rest(urls: &Urls, listing: &Listing<'_>, purchase: &Purchase) -> Value {
    let Some(holder) = listing.holder(purchase) else {
        return Value::Null;
    };
    let plan = |id| listing.plan(id).map(|p| PlanView::new(urls, p));
    let pending = purchase.pending.as_ref().map(|change| {
        json!({
            "effective_date": change.effective_date,
            "unit_count": change.unit_count,
            "id": change.id,
            "plan": plan(change.plan_id),
            "is_installed": holder.installed,
        })
    });
    let mut out = holder_rest(&holder, listing.stubbed(), urls);
    out["marketplace_pending_change"] = json!(pending);
    out["marketplace_purchase"] = json!({
        "billing_cycle": purchase.billing_cycle,
        "next_billing_date": purchase.next_billing_date,
        "is_installed": holder.installed,
        "unit_count": purchase.unit_count,
        "on_free_trial": purchase.on_free_trial,
        "free_trial_ends_on": purchase.free_trial_ends_on,
        "updated_at": purchase.updated_at,
        "plan": plan(purchase.plan_id),
    });
    out
}

fn invalid_field(field: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "MarketplacePurchase".to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: None,
        value: None,
    })
}

fn accounts(ctx: &Ctx<'_>, listing: &Listing<'_>) -> Result<Reply, ApiError> {
    let updated = match ctx.query().get("sort") {
        None | Some("created") => false,
        Some("updated") => true,
        Some(_) => return Err(invalid_field("sort")),
    };
    let direction = ctx
        .query()
        .get("sort")
        .and_then(|_| ctx.query().get("direction"));
    let ascending = match direction {
        None | Some("desc") => false,
        Some("asc") => true,
        Some(_) => return Err(invalid_field("direction")),
    };
    let plan_id = ctx.param_i64("plan_id")?;
    if !listing.stubbed() && listing.plan(plan_id).is_none() {
        return Err(ApiError::not_found());
    }
    let mut on_plan = listing.on_plan(plan_id);
    on_plan.sort_by_key(|p| {
        let at = if updated { p.updated_at } else { p.created_at };
        (at, p.id)
    });
    if !ascending {
        on_plan.reverse();
    }
    let urls = ctx.urls();
    ctx.page(&on_plan, |p| purchase_rest(urls, listing, p))
}

fn account(ctx: &Ctx<'_>, listing: &Listing<'_>) -> Result<Reply, ApiError> {
    let id = ctx.param_i64("account_id")?;
    let purchase = listing
        .of_account(id)
        .filter(|p| listing.holder(p).is_some())
        .ok_or_else(ApiError::not_found)?;
    Reply::json(&purchase_rest(ctx.urls(), listing, purchase))
}

fn user_purchase(urls: &Urls, listing: &Listing<'_>, purchase: &Purchase) -> Value {
    let account = listing
        .holder(purchase)
        .map(|h| holder_rest(&h, listing.stubbed(), urls));
    json!({
        "billing_cycle": purchase.billing_cycle,
        "next_billing_date": purchase.next_billing_date,
        "on_free_trial": purchase.on_free_trial,
        "free_trial_ends_on": purchase.free_trial_ends_on,
        "unit_count": purchase.unit_count,
        "updated_at": purchase.updated_at,
        "account": account,
        "plan": listing.plan(purchase.plan_id).map(|p| PlanView::new(urls, p)),
    })
}

fn billed(tx: &Tx, user_id: i64) -> Vec<i64> {
    let mut ids = vec![user_id];
    ids.extend(
        tx.table::<Memberships>()
            .memberships_of(user_id)
            .filter(|m| m.role == OrgRole::Admin && m.state == MembershipState::Active)
            .map(|m| m.org_id),
    );
    ids
}

fn mine(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let (app_id, user_id, scope) = match ctx.actor() {
        Actor::User { token, user } if token.kind == TokenKind::User => {
            (token.app_id, user.id, token.installation_id)
        }
        _ => (None, 0, None),
    };
    let Some(app_id) = app_id else {
        return ctx.page(&Vec::<Value>::new(), Clone::clone);
    };
    let target = scope.map(|id| {
        tx.table::<Installations>()
            .get(id)
            .map(|installation| installation.account_id)
    });
    let listing = Listing::Live { tx, app_id };
    let accounts = tx.table::<Accounts>();
    let billed = billed(tx, user_id);
    let rows: Vec<&Purchase> = tx
        .table::<Purchases>()
        .children(app_id)
        .map(AsRef::as_ref)
        .filter(|p| p.buyer_id == user_id || billed.contains(&p.account_id))
        .filter(|p| target.is_none_or(|target| target == Some(p.account_id)))
        .filter(|p| accounts.get(p.account_id).is_some())
        .collect();
    let urls = ctx.urls();
    ctx.page(&rows, |p| user_purchase(urls, &listing, p))
}

fn stubbed_mine(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let listing = Listing::Stub;
    let urls = ctx.urls();
    let all: Vec<Value> = STUB
        .purchases
        .iter()
        .map(|(p, _)| user_purchase(urls, &listing, p))
        .collect();
    Reply::json(&all)
}
