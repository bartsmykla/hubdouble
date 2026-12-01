use std::fmt::Write as _;
use std::sync::Arc;

use http::header::LINK;
use hubdouble_api_checks::actions;
use hubdouble_auth::Actor;
use hubdouble_model::{Account, ApiError, Grant, Requirement, Scope, Timestamp, Visibility};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Repos, Rows, Tx};
use serde::{Deserialize, Deserializer, Serialize};

use crate::emails;
use crate::followers::Follows;

const SIGNED_IN: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};
const PROFILE_WRITE: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[Grant::write("profile")],
    all_of: &[],
    scopes: &["user"],
};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("users/get-authenticated", SIGNED_IN, authenticated);
    registry.handle("users/get-by-username", Requirement::public(), by_username);
    registry.handle("users/get-by-id", Requirement::public(), by_id);
    registry.handle("users/update-authenticated", PROFILE_WRITE, update);
    registry.handle("users/list", Requirement::public(), list);
}

/// What the profile of a user holds beside the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) user_id: i64,
    pub(crate) hireable: Option<bool>,
}

impl Entity for Profile {
    fn id(&self) -> i64 {
        self.user_id
    }
}

pub(crate) type Profiles = Rows<Profile>;

#[derive(Serialize)]
struct Plan {
    name: &'static str,
    space: i64,
    collaborators: i64,
    private_repos: i64,
}

#[derive(Serialize)]
struct PrivateFields {
    private_gists: i64,
    total_private_repos: usize,
    owned_private_repos: usize,
    disk_usage: i64,
    collaborators: i64,
    two_factor_authentication: bool,
    plan: Plan,
}

#[derive(Serialize)]
pub(crate) struct User {
    #[serde(flatten)]
    simple: SimpleUser,
    name: Option<String>,
    company: Option<String>,
    blog: Option<String>,
    location: Option<String>,
    email: Option<String>,
    hireable: Option<bool>,
    bio: Option<String>,
    twitter_username: Option<String>,
    public_repos: usize,
    public_gists: i64,
    followers: usize,
    following: usize,
    created_at: Timestamp,
    updated_at: Timestamp,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    private: Option<PrivateFields>,
}

pub(crate) fn render(tx: &Tx, urls: &Urls, a: &Account, own: bool) -> User {
    let (public, private) =
        tx.table::<Repos>()
            .children(a.id)
            .fold((0, 0), |(public, private), r| {
                if r.visibility == Visibility::Public {
                    (public + 1, private)
                } else {
                    (public, private + 1)
                }
            });
    let follows = tx.table::<Follows>();
    let mut simple = SimpleUser::new(urls, a);
    simple.user_view_type = if own { "private" } else { "public" };
    User {
        simple,
        name: a.name.clone(),
        company: a.company.clone(),
        blog: a.blog.clone(),
        location: a.location.clone(),
        email: a.email.clone(),
        hireable: tx.table::<Profiles>().get(a.id).and_then(|p| p.hireable),
        bio: a.bio.clone(),
        twitter_username: a.twitter_username.clone(),
        public_repos: public,
        public_gists: 0,
        followers: follows.followers_count(a.id),
        following: follows.following_count(a.id),
        created_at: a.created_at,
        updated_at: a.updated_at,
        private: own.then_some(PrivateFields {
            private_gists: 0,
            total_private_repos: private,
            owned_private_repos: private,
            disk_usage: 0,
            collaborators: 0,
            two_factor_authentication: false,
            plan: Plan {
                name: "free",
                space: 976_562_499,
                collaborators: 0,
                private_repos: 10_000,
            },
        }),
    }
}

fn own(ctx: &Ctx<'_>, a: &Account) -> bool {
    matches!(ctx.actor(), Actor::User { user, .. } if user.id == a.id)
}

/// The signed-in user as the store holds them now.
pub(crate) fn me(ctx: &Ctx<'_>) -> Result<Arc<Account>, ApiError> {
    let Actor::User { user, .. } = ctx.actor() else {
        return Err(ApiError::unauthorized());
    };
    ctx.tx()
        .table::<Accounts>()
        .get(user.id)
        .cloned()
        .ok_or_else(ApiError::unauthorized)
}

fn authenticated(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    Ok(Reply::json(&render(ctx.tx(), ctx.urls(), &user, true))?.modified(user.updated_at))
}

#[derive(Default)]
enum Sent {
    #[default]
    Absent,
    Value(Option<String>),
}

impl<'de> Deserialize<'de> for Sent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Sent, D::Error> {
        Option::<String>::deserialize(d).map(Sent::Value)
    }
}

#[derive(Deserialize)]
struct Update {
    #[serde(default)]
    name: Sent,
    #[serde(default)]
    email: Sent,
    #[serde(default)]
    blog: Sent,
    #[serde(default)]
    twitter_username: Sent,
    #[serde(default)]
    company: Sent,
    #[serde(default)]
    location: Sent,
    #[serde(default)]
    bio: Sent,
    hireable: Option<bool>,
}

fn set(field: &mut Option<String>, sent: Sent) {
    if let Sent::Value(value) = sent {
        *field = value.filter(|v| !v.is_empty());
    }
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let body: Update = ctx.body()?;
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let mut account = (*user).clone();
    if matches!(body.email, Sent::Value(_)) {
        emails::adopt(tx, &user)?;
    }
    set(&mut account.name, body.name);
    set(&mut account.email, body.email);
    set(&mut account.twitter_username, body.twitter_username);
    set(&mut account.company, body.company);
    set(&mut account.location, body.location);
    set(&mut account.bio, body.bio);
    if let Sent::Value(blog) = body.blog {
        account.blog = blog;
    }
    account.updated_at = now;
    tx.table_mut::<Accounts>().replace(account.clone())?;
    if let Some(hireable) = body.hireable {
        tx.table_mut::<Profiles>().replace(Profile {
            user_id: account.id,
            hireable: Some(hireable),
        })?;
    }
    Ok(Reply::json(&render(ctx.tx(), ctx.urls(), &account, true))?.modified(now))
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let since = ctx
        .query()
        .get("since")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map_or(0, |n| n.max(0));
    let per_page = ctx.per_page();
    let mut rows = ctx.tx().table::<Accounts>().since(since.saturating_add(1));
    let page: Vec<&Arc<Account>> = rows.by_ref().take(per_page).collect();
    let more = rows.next().is_some();
    let rendered: Vec<SimpleUser> = page
        .iter()
        .map(|a| SimpleUser::new(ctx.urls(), a))
        .collect();
    let api = &ctx.urls().api;
    let mut link = String::new();
    if let Some(last) = page.last().filter(|_| more) {
        let query = ctx.link_query("since", &last.id.to_string());
        let _ = write!(link, "<{api}/users?{query}>; rel=\"next\", ");
    }
    let _ = write!(link, "<{api}/users{{?since}}>; rel=\"first\"");
    Reply::json(&rendered)?.header(LINK, &link)
}

fn builtin(tx: &Tx, matches: impl Fn(&Account) -> bool) -> Option<Account> {
    let owner = actions::owner();
    let accounts = tx.table::<Accounts>();
    let free = accounts.by_login(&owner.login).is_none() && accounts.get(owner.id).is_none();
    if free && matches(&owner) {
        return Some(owner);
    }
    Some(Account::ghost()).filter(matches)
}

fn reply(
    ctx: &Ctx<'_>,
    found: Option<&Arc<Account>>,
    builtin: impl FnOnce() -> Option<Account>,
) -> Result<Reply, ApiError> {
    if let Some(account) = found {
        return Ok(
            Reply::json(&render(ctx.tx(), ctx.urls(), account, own(ctx, account)))?
                .modified(account.updated_at),
        );
    }
    let account = builtin().ok_or_else(ApiError::not_found)?;
    Ok(Reply::json(&render(ctx.tx(), ctx.urls(), &account, false))?.modified(account.updated_at))
}

fn by_username(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let login = ctx.param("username")?;
    let found = ctx.tx().table::<Accounts>().by_login(login);
    reply(ctx, found, || {
        builtin(ctx.tx(), |a| a.login.eq_ignore_ascii_case(login))
    })
}

fn by_id(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = ctx.param_i64("account_id")?;
    let found = ctx.tx().table::<Accounts>().get(id);
    reply(ctx, found, || builtin(ctx.tx(), |a| a.id == id))
}
