use std::fmt::Write as _;
use std::sync::Arc;

use http::header::LINK;
use hubdouble_api_checks::actions;
use hubdouble_auth::Actor;
use hubdouble_model::{
    Account, AccountKind, ApiError, Grant, Requirement, Scope, Timestamp, Visibility,
};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Repos, Rows, Tx};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::emails;
use crate::followers::Follows;

pub(crate) const SIGNED_IN: Requirement = Requirement {
    scope: Scope::User,
    any_of: &[],
    all_of: &[],
    scopes: &[],
};
pub(crate) const PROFILE_WRITE: Requirement = Requirement {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) user_id: i64,
    pub(crate) hireable: Option<bool>,
    pub(crate) holds_addresses: bool,
    pub(crate) email: Option<String>,
}

impl Profile {
    fn new(user_id: i64) -> Profile {
        Profile {
            user_id,
            hireable: None,
            holds_addresses: false,
            email: None,
        }
    }
}

pub(crate) fn profile_email(tx: &Tx, a: &Account) -> Option<String> {
    match tx.table::<Profiles>().get(a.id) {
        Some(profile) if profile.holds_addresses => profile.email.clone(),
        _ if a.kind != AccountKind::Organization && !a.verified_email => None,
        _ => a.email.clone().filter(|email| emails::seeded_form(email)),
    }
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
        email: profile_email(tx, a),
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

fn modified(tx: &Tx, a: &Account) -> Timestamp {
    tx.table::<Follows>()
        .changed(a.id)
        .map_or(a.updated_at, |changed| changed.max(a.updated_at))
}

fn authenticated(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let tx = ctx.tx();
    Ok(Reply::json(&render(tx, ctx.urls(), &user, true))?.modified(modified(tx, &user)))
}

#[derive(Default)]
enum Sent<T> {
    #[default]
    Absent,
    Value(Option<T>),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Sent<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Sent<T>, D::Error> {
        Option::<T>::deserialize(d).map(Sent::Value)
    }
}

#[derive(Deserialize)]
struct Update {
    #[serde(default)]
    name: Sent<String>,
    #[serde(default)]
    email: Sent<String>,
    #[serde(default)]
    blog: Sent<String>,
    #[serde(default)]
    twitter_username: Sent<String>,
    #[serde(default)]
    company: Sent<String>,
    #[serde(default)]
    location: Sent<String>,
    #[serde(default)]
    bio: Sent<String>,
    #[serde(default)]
    hireable: Sent<bool>,
}

fn set(field: &mut Option<String>, sent: Sent<String>) {
    if let Sent::Value(value) = sent {
        *field = value.filter(|v| !v.is_empty());
    }
}

pub(crate) fn invalid_request(detail: impl std::fmt::Display) -> ApiError {
    ApiError::unprocessable(format!("Invalid request.\n\n{detail}"))
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let sent: Value = ctx.body()?;
    if !sent.is_object() {
        return Err(invalid_request("The body is not an object."));
    }
    let body: Update = serde_json::from_value(sent).map_err(invalid_request)?;
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let shown_before = profile_email(tx, &user);
    let hireable_before = profile(tx, user.id).hireable;
    if let Sent::Value(email) = body.email {
        let shown = match email.filter(|e| !e.is_empty()) {
            None => Some(None),
            Some(email) => emails::shown_on_profile(tx, &user, &email).map(Some),
        };
        if let Some(shown) = shown {
            emails::adopt(tx, &user)?;
            let current = profile(tx, user.id);
            tx.table_mut::<Profiles>().replace(Profile {
                email: shown,
                ..current
            })?;
        }
    }
    if let Sent::Value(hireable) = body.hireable {
        let profile = Profile {
            hireable,
            ..profile(tx, user.id)
        };
        tx.table_mut::<Profiles>().replace(profile)?;
    }
    let stored = tx
        .table::<Accounts>()
        .get(user.id)
        .cloned()
        .ok_or_else(ApiError::unauthorized)?;
    let mut account = (*stored).clone();
    set(&mut account.name, body.name);
    set(&mut account.twitter_username, body.twitter_username);
    set(&mut account.company, body.company);
    set(&mut account.location, body.location);
    set(&mut account.bio, body.bio);
    if let Sent::Value(blog) = body.blog {
        account.blog = blog;
    }
    let changed = account != *stored
        || profile_email(tx, &account) != shown_before
        || profile(tx, user.id).hireable != hireable_before;
    if changed {
        account.updated_at = now;
        tx.table_mut::<Accounts>().replace(account.clone())?;
    }
    let tx = ctx.tx();
    Ok(Reply::json(&render(tx, ctx.urls(), &account, true))?.modified(modified(tx, &account)))
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let since = ctx.query().get("since").map_or(0, leading_integer);
    let per_page = ctx.per_page();
    let tx = ctx.tx();
    let mut rows: Vec<Arc<Account>> = since
        .checked_add(1)
        .into_iter()
        .flat_map(|first| tx.table::<Accounts>().since(first))
        .take(per_page.saturating_add(1))
        .cloned()
        .collect();
    rows.extend(builtins(tx).filter(|a| a.id > since).map(Arc::new));
    rows.sort_by_key(|a| a.id);
    let more = rows.len() > per_page;
    rows.truncate(per_page);
    let rendered: Vec<SimpleUser> = rows
        .iter()
        .map(|a| SimpleUser::new(ctx.urls(), a))
        .collect();
    let api = &ctx.urls().api;
    let mut link = String::new();
    if let Some(last) = rows.last().filter(|_| more) {
        let query = ctx.link_query("since", &last.id.to_string());
        let _ = write!(link, "<{api}/users?{query}>; rel=\"next\", ");
    }
    let _ = write!(link, "<{api}/users{{?since}}>; rel=\"first\"");
    Reply::json(&rendered)?.header(LINK, &link)
}

/// Ruby's `String#to_i`: the leading number after white space and a sign, `0` without one, and
/// `0` for a negative number, which no ID is.
pub(crate) fn leading_integer(text: &str) -> i64 {
    let text = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let mut value = 0_i64;
    let mut after_digit = false;
    for byte in digits.bytes() {
        if byte.is_ascii_digit() {
            value = value
                .saturating_mul(10)
                .saturating_add(i64::from(byte - b'0'));
            after_digit = true;
        } else if byte == b'_' && after_digit {
            after_digit = false;
        } else {
            break;
        }
    }
    if negative { 0 } else { value }
}

fn builtins(tx: &Tx) -> impl Iterator<Item = Account> {
    let owner = actions::owner();
    let accounts = tx.table::<Accounts>();
    let free = accounts.by_login(&owner.login).is_none() && accounts.get(owner.id).is_none();
    free.then_some(owner)
        .into_iter()
        .chain(std::iter::once(Account::ghost()))
}

pub(crate) fn builtin(tx: &Tx, matches: impl Fn(&Account) -> bool) -> Option<Account> {
    builtins(tx).find(|a| matches(a))
}

pub(crate) fn profile(tx: &Tx, user_id: i64) -> Profile {
    tx.table::<Profiles>()
        .get(user_id)
        .map_or_else(|| Profile::new(user_id), |p| (**p).clone())
}

fn reply(
    ctx: &Ctx<'_>,
    found: Option<&Arc<Account>>,
    builtin: impl FnOnce() -> Option<Account>,
) -> Result<Reply, ApiError> {
    if let Some(account) = found {
        return Ok(
            Reply::json(&render(ctx.tx(), ctx.urls(), account, own(ctx, account)))?
                .modified(modified(ctx.tx(), account)),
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
