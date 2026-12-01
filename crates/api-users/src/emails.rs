use std::sync::Arc;

use http::StatusCode;
use hubdouble_model::{
    Account, AccountKind, ApiError, FieldError, Grant, Requirement, Scope, Timestamp,
};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Entity, Rows, Tx, TxMut};
use serde::Serialize;
use serde_json::Value;

use crate::users::{self, Profile, Profiles, me};

const READ: Requirement = Requirement {
    any_of: &[Grant::read("emails")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["user", "user:email"],
};
const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("emails")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["user"],
};

const MAX_LENGTH: usize = 100;

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("users/list-emails-for-authenticated-user", READ, list);
    registry.handle(
        "users/list-public-emails-for-authenticated-user",
        READ,
        public,
    );
    registry.handle("users/add-email-for-authenticated-user", WRITE, add);
    registry.handle("users/delete-email-for-authenticated-user", WRITE, delete);
    registry.handle(
        "users/set-primary-email-visibility-for-authenticated-user",
        WRITE,
        set_visibility,
    );
}

/// One address of a user. Before the first write to a user's addresses, the account's own
/// `email` stands for a verified, public primary address without a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Address {
    pub(crate) id: i64,
    pub(crate) user_id: i64,
    pub(crate) email: String,
    pub(crate) primary: bool,
    pub(crate) verified: bool,
    pub(crate) private: bool,
}

impl Entity for Address {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.email.to_lowercase()]
    }
}

pub(crate) type Emails = Rows<Address>;

#[derive(Serialize)]
struct Rendered {
    email: String,
    primary: bool,
    verified: bool,
    visibility: Option<&'static str>,
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// `public` for the address that the profile shows, `private` for a primary address that the
/// user hides, and none for every other address.
fn render(e: &Address, profile_email: Option<&str>) -> Rendered {
    let shown = profile_email.is_some_and(|p| same(p, &e.email));
    Rendered {
        email: e.email.clone(),
        primary: e.primary,
        verified: e.verified,
        visibility: if shown {
            Some("public")
        } else if e.primary && e.private {
            Some("private")
        } else {
            None
        },
    }
}

fn holds_addresses(tx: &Tx, user_id: i64) -> bool {
    tx.table::<Profiles>()
        .get(user_id)
        .is_some_and(|p| p.holds_addresses)
}

/// The address that the account's `email` stands for until the user's addresses are rows: none
/// once they are, and none when another user holds that address.
fn implied(tx: &Tx, account: &Account) -> Option<Address> {
    if holds_addresses(tx, account.id) {
        return None;
    }
    account
        .email
        .as_ref()
        .filter(|email| tx.table::<Emails>().by_key(&email.to_lowercase()).is_none())
        .map(|email| Address {
            id: 0,
            user_id: account.id,
            email: email.clone(),
            primary: true,
            verified: account.verified_email,
            private: false,
        })
}

fn held(tx: &Tx, account: &Account) -> Vec<Arc<Address>> {
    if holds_addresses(tx, account.id) {
        tx.table::<Emails>().children(account.id).cloned().collect()
    } else {
        implied(tx, account).map(Arc::new).into_iter().collect()
    }
}

/// Writes the row of the address that the account's `email` stands for, once, and marks the
/// user's addresses as rows, so that no later change of the profile or of the rows makes the
/// account's `email` an address again.
pub(crate) fn adopt(tx: &mut TxMut<'_>, account: &Account) -> Result<(), ApiError> {
    if holds_addresses(tx, account.id) {
        return Ok(());
    }
    if let Some(row) = implied(tx, account) {
        let id = tx.next_id();
        tx.table_mut::<Emails>().insert(Address { id, ..row })?;
    }
    let profile = Profile {
        holds_addresses: true,
        ..users::profile(tx, account.id)
    };
    tx.table_mut::<Profiles>().replace(profile)?;
    Ok(())
}

/// The spelling of `email` that the profile may show: an address of the user that GitHub
/// verified, unless the user hides the primary address. Call it after [`adopt`].
pub(crate) fn shown_on_profile(tx: &Tx, user_id: i64, email: &str) -> Option<String> {
    let emails = tx.table::<Emails>();
    if emails.children(user_id).any(|e| e.primary && e.private) {
        return None;
    }
    emails
        .by_key(&email.trim().to_lowercase())
        .filter(|e| e.user_id == user_id && e.verified)
        .map(|e| e.email.clone())
}

fn invalid_request(detail: &str) -> ApiError {
    ApiError::unprocessable(format!("Invalid request.\n\n{detail}"))
}

fn refused(code: &str, email: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "UserEmail".to_owned(),
        field: "email".to_owned(),
        code: code.to_owned(),
        message: None,
        value: Some(Value::from(email)),
    })
}

fn named(ctx: &Ctx<'_>) -> Result<Vec<String>, ApiError> {
    let list = match ctx.body::<Value>()? {
        Value::Object(mut map) => match map.remove("emails") {
            Some(Value::String(_)) => {
                return Err(invalid_request("\"emails\" is not an array."));
            }
            list => list,
        },
        other => Some(other),
    };
    let texts = match list {
        Some(Value::String(one)) => vec![one],
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => Ok(s),
                _ => Err(invalid_request("An email address is not a string.")),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid_request("\"emails\" is not an array.")),
        None => return Err(invalid_request("\"emails\" wasn't supplied.")),
    };
    if texts.is_empty() {
        return Err(invalid_request("No email address was supplied."));
    }
    Ok(texts)
}

fn well_formed(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= MAX_LENGTH
        && !local.is_empty()
        && !domain.contains('@')
        && domain.split('.').count() >= 2
        && domain.split('.').all(|label| !label.is_empty())
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn taken(tx: &Tx, user_id: i64, email: &str) -> bool {
    tx.table::<Emails>().by_key(&email.to_lowercase()).is_some()
        || tx.table::<Accounts>().iter().any(|a| {
            a.id != user_id
                && a.kind == AccountKind::User
                && !holds_addresses(tx, a.id)
                && a.email.as_deref().is_some_and(|held| same(held, email))
        })
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let emails = held(ctx.tx(), &user);
    ctx.page(&emails, |e| render(e, user.email.as_deref()))
}

fn public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let shown = user.email.as_deref();
    let emails: Vec<Arc<Address>> = held(ctx.tx(), &user)
        .into_iter()
        .filter(|e| shown.is_some_and(|s| same(s, &e.email)))
        .collect();
    ctx.page(&emails, |e| render(e, shown))
}

fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let mut wanted: Vec<String> = Vec::new();
    for email in named(ctx)? {
        let email = email.trim().to_owned();
        if !well_formed(&email) {
            return Err(refused("invalid", &email));
        }
        if wanted.iter().any(|w| same(w, &email)) {
            continue;
        }
        wanted.push(email);
    }
    let tx = ctx.tx_mut()?;
    adopt(tx, &user)?;
    let mut added = Vec::with_capacity(wanted.len());
    for email in wanted {
        if taken(tx, user.id, &email) {
            return Err(refused("already_exists", &email));
        }
        let id = tx.next_id();
        added.push(tx.table_mut::<Emails>().insert(Address {
            id,
            user_id: user.id,
            email,
            primary: false,
            verified: false,
            private: false,
        })?);
    }
    let rendered: Vec<Rendered> = added.iter().map(|e| render(e, None)).collect();
    Ok(Reply::json(&rendered)?.status(StatusCode::CREATED))
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let names = named(ctx)?;
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    adopt(tx, &user)?;
    let mut shown = user.email.is_some();
    let mut doomed = Vec::with_capacity(names.len());
    for name in &names {
        let row = tx
            .table::<Emails>()
            .by_key(&name.trim().to_lowercase())
            .filter(|e| e.user_id == user.id)
            .ok_or_else(ApiError::not_found)?;
        if row.primary {
            return Err(refused("invalid", &row.email));
        }
        if user.email.as_deref().is_some_and(|s| same(s, &row.email)) {
            shown = false;
        }
        doomed.push(row.id);
    }
    tx.table_mut::<Emails>().remove_all(doomed);
    if user.email.is_some() && !shown {
        tx.table_mut::<Accounts>().replace(Account {
            email: None,
            updated_at: now,
            ..(*user).clone()
        })?;
    }
    Ok(Reply::empty())
}

fn set_visibility(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let private = match ctx.body::<Value>()?.get("visibility") {
        Some(Value::String(v)) if v == "public" => false,
        Some(Value::String(v)) if v == "private" => true,
        Some(_) => {
            return Err(invalid_request(
                "\"visibility\" is not one of public, private.",
            ));
        }
        None => return Err(invalid_request("\"visibility\" wasn't supplied.")),
    };
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    adopt(tx, &user)?;
    let primary = tx
        .table::<Emails>()
        .children(user.id)
        .find(|e| e.primary)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let updated = Address {
        private,
        ..(*primary).clone()
    };
    publish(tx, &user, &updated, now)?;
    let shown = (!private).then_some(updated.email.as_str());
    let reply = Reply::json(&[render(&updated, shown)])?;
    tx.table_mut::<Emails>().replace(updated)?;
    Ok(reply)
}

/// Makes the profile show a public primary address and hide a private one.
fn publish(
    tx: &mut TxMut<'_>,
    account: &Account,
    primary: &Address,
    now: Timestamp,
) -> Result<(), ApiError> {
    let email = (!primary.private).then(|| primary.email.clone());
    if account.email == email && account.verified_email == primary.verified {
        return Ok(());
    }
    tx.table_mut::<Accounts>().replace(Account {
        email,
        verified_email: primary.verified,
        updated_at: now,
        ..account.clone()
    })?;
    Ok(())
}

pub(crate) struct Seeded {
    pub(crate) email: String,
    pub(crate) primary: bool,
    pub(crate) verified: bool,
    pub(crate) private: Option<bool>,
}

/// Sets what only GitHub decides for an address: whether it is verified and whether it is the
/// primary one.
pub(crate) fn seed(
    tx: &mut TxMut<'_>,
    account: &Account,
    s: Seeded,
    now: Timestamp,
) -> Result<(), ApiError> {
    if !well_formed(&s.email) {
        return Err(refused("invalid", &s.email));
    }
    adopt(tx, account)?;
    let existing = tx
        .table::<Emails>()
        .by_key(&s.email.to_lowercase())
        .cloned();
    if existing.as_ref().is_some_and(|e| e.user_id != account.id)
        || existing.is_none() && taken(tx, account.id, &s.email)
    {
        return Err(refused("already_exists", &s.email));
    }
    let id = match &existing {
        Some(row) => row.id,
        None => tx.next_id(),
    };
    let primary = s.primary || existing.as_ref().is_some_and(|e| e.primary);
    let row = Address {
        id,
        user_id: account.id,
        email: s.email,
        primary,
        verified: s.verified,
        private: s
            .private
            .or(existing.as_ref().map(|e| e.private))
            .unwrap_or(false),
    };
    if primary {
        let others: Vec<Arc<Address>> = tx
            .table::<Emails>()
            .children(account.id)
            .filter(|e| e.primary && e.id != id)
            .cloned()
            .collect();
        for other in others {
            tx.table_mut::<Emails>().replace(Address {
                primary: false,
                private: false,
                ..(*other).clone()
            })?;
        }
        publish(tx, account, &row, now)?;
    }
    tx.table_mut::<Emails>().replace(row)?;
    Ok(())
}

pub(crate) fn forget(tx: &mut TxMut<'_>, user_id: i64) {
    tx.table_mut::<Emails>().remove_children(user_id);
}
