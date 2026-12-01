use std::collections::HashSet;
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

const LOCAL_MARKS: &str = "!#$%&'*+/=?^_`{|}~-";
const MAX_LOCAL: usize = 64;
const MAX_DOMAIN: usize = 253;
const MAX_ADDRESS: usize = 254;
const MAX_LABEL: usize = 63;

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
        vec![folded(&self.email)]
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

fn folded(email: &str) -> String {
    email.chars().flat_map(char::to_lowercase).collect()
}

fn same(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

fn render(e: &Address, profile_email: Option<&str>) -> Rendered {
    let shown = e.verified && profile_email.is_some_and(|p| same(p, &e.email));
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

fn implied_holder(tx: &Tx, email: &str) -> Option<i64> {
    if tx.table::<Emails>().by_key(&folded(email)).is_some() {
        return None;
    }
    tx.table::<Accounts>()
        .iter()
        .find(|a| {
            a.kind != AccountKind::Organization
                && a.email.as_deref().is_some_and(|held| same(held, email))
        })
        .filter(|a| !holds_addresses(tx, a.id))
        .map(|a| a.id)
}

fn implied(tx: &Tx, account: &Account) -> Option<Address> {
    account
        .email
        .as_ref()
        .filter(|email| seeded_form(email) && implied_holder(tx, email) == Some(account.id))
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

pub(crate) fn adopt(tx: &mut TxMut<'_>, account: &Account) -> Result<(), ApiError> {
    if holds_addresses(tx, account.id) {
        return Ok(());
    }
    let before = users::profile_email(tx, account);
    let row = implied(tx, account);
    let shown = row.as_ref().filter(|r| r.verified).map(|r| r.email.clone());
    if let Some(row) = row {
        let id = tx.next_id();
        tx.table_mut::<Emails>().insert(Address { id, ..row })?;
    }
    let changes_profile = before != shown;
    let profile = Profile {
        holds_addresses: true,
        email: shown,
        ..users::profile(tx, account.id)
    };
    tx.table_mut::<Profiles>().replace(profile)?;
    let current = tx.table::<Accounts>().get(account.id).cloned();
    if let Some(current) = current.filter(|_| changes_profile) {
        let now = tx.now();
        tx.table_mut::<Accounts>().replace(Account {
            updated_at: now,
            ..(*current).clone()
        })?;
    }
    Ok(())
}

pub(crate) fn holder<'t>(tx: &'t Tx, login: &str) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)
        .ok_or_else(|| ApiError::unprocessable(format!("no user or bot {login}")))
}

pub(crate) fn shown_on_profile(tx: &Tx, account: &Account, email: &str) -> Option<String> {
    let held = held(tx, account);
    if held.iter().any(|e| e.primary && e.private) {
        return None;
    }
    held.iter()
        .find(|e| e.verified && same(&e.email, email.trim()))
        .map(|e| e.email.clone())
}

fn show(
    tx: &mut TxMut<'_>,
    account: &Account,
    email: Option<String>,
    now: Timestamp,
) -> Result<(), ApiError> {
    let profile = users::profile(tx, account.id);
    if profile.email == email {
        return Ok(());
    }
    tx.table_mut::<Profiles>()
        .replace(Profile { email, ..profile })?;
    let current = tx.table::<Accounts>().get(account.id).cloned();
    if let Some(current) = current {
        tx.table_mut::<Accounts>().replace(Account {
            updated_at: now,
            ..(*current).clone()
        })?;
    }
    Ok(())
}

/// The addresses that GitHub counts as verified ones of an account: those that the account
/// holds verified, and its `users.noreply.github.com` addresses.
pub(crate) struct Verified<'a> {
    account: &'a Account,
    held: HashSet<String>,
}

impl<'a> Verified<'a> {
    pub(crate) fn of(tx: &Tx, account: &'a Account) -> Verified<'a> {
        Verified {
            account,
            held: held(tx, account)
                .iter()
                .filter(|e| e.verified)
                .map(|e| folded(&e.email))
                .collect(),
        }
    }

    pub(crate) fn holds(&self, email: &str) -> bool {
        let noreply = email
            .rsplit_once('@')
            .filter(|(_, domain)| domain.eq_ignore_ascii_case("users.noreply.github.com"))
            .is_some_and(|(local, _)| {
                let login = match local.split_once('+') {
                    Some((id, login)) if id == self.account.id.to_string() => login,
                    Some(_) => return false,
                    None => local,
                };
                login.eq_ignore_ascii_case(&self.account.login)
            });
        noreply || self.held.contains(&folded(email))
    }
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
    address(email, false)
}

pub(crate) fn seeded_form(email: &str) -> bool {
    address(email, true)
}

fn address(email: &str, seeded: bool) -> bool {
    let Some((local, domain)) = email.rsplit_once('@') else {
        return false;
    };
    let a_label = |label: &str| {
        seeded
            && label
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case("xn--"))
    };
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= MAX_LABEL
            && (label.as_bytes().get(2..4) != Some(b"--") || a_label(label))
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    let atom = |atom: &str| {
        !atom.is_empty()
            && atom
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || LOCAL_MARKS.contains(c))
    };
    email.len() <= MAX_ADDRESS
        && local.len() <= MAX_LOCAL
        && domain.len() <= MAX_DOMAIN
        && local.split('.').all(atom)
        && (seeded || domain.split('.').count() >= 2)
        && domain.split('.').all(label)
}

fn taken(tx: &Tx, user_id: i64, email: &str) -> bool {
    tx.table::<Emails>().by_key(&folded(email)).is_some()
        || implied_holder(tx, email).is_some_and(|holder| holder != user_id)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let shown = users::profile_email(ctx.tx(), &user);
    let emails = held(ctx.tx(), &user);
    ctx.page(&emails, |e| render(e, shown.as_deref()))
}

fn public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let shown = users::profile_email(ctx.tx(), &user);
    let emails: Vec<Arc<Address>> = held(ctx.tx(), &user)
        .into_iter()
        .filter(|e| e.verified && shown.as_deref().is_some_and(|s| same(s, &e.email)))
        .collect();
    ctx.page(&emails, |e| render(e, shown.as_deref()))
}

fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let mut wanted: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for email in named(ctx)? {
        let email = email.trim().to_owned();
        if !well_formed(&email) {
            return Err(refused("invalid", &email));
        }
        if seen.insert(folded(&email)) {
            wanted.push(email);
        }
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
    let shown = users::profile(tx, user.id).email;
    let mut hides = false;
    let mut doomed = Vec::with_capacity(names.len());
    for name in &names {
        let row = tx
            .table::<Emails>()
            .by_key(&folded(name.trim()))
            .filter(|e| e.user_id == user.id)
            .ok_or_else(ApiError::not_found)?;
        if row.primary {
            return Err(refused("invalid", &row.email));
        }
        hides |= shown.as_deref().is_some_and(|s| same(s, &row.email));
        doomed.push(row.id);
    }
    tx.table_mut::<Emails>().remove_all(doomed);
    if hides {
        show(tx, &user, None, now)?;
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
    let shown = publish(tx, &user, &updated, now)?;
    let reply = Reply::json(&[render(&updated, shown.as_deref())])?;
    tx.table_mut::<Emails>().replace(updated)?;
    Ok(reply)
}

fn publish(
    tx: &mut TxMut<'_>,
    account: &Account,
    primary: &Address,
    now: Timestamp,
) -> Result<Option<String>, ApiError> {
    let shown = (!primary.private && primary.verified).then(|| primary.email.clone());
    show(tx, account, shown.clone(), now)?;
    let current = tx.table::<Accounts>().get(account.id).cloned();
    if let Some(current) = current.filter(|a| a.verified_email != primary.verified) {
        tx.table_mut::<Accounts>().replace(Account {
            verified_email: primary.verified,
            updated_at: now,
            ..(*current).clone()
        })?;
    }
    Ok(shown)
}

pub(crate) struct Seeded {
    pub(crate) email: String,
    pub(crate) primary: bool,
    pub(crate) verified: bool,
    pub(crate) private: Option<bool>,
}

pub(crate) fn seed(
    tx: &mut TxMut<'_>,
    account: &Account,
    s: Seeded,
    now: Timestamp,
) -> Result<(), ApiError> {
    if !seeded_form(&s.email) {
        return Err(refused("invalid", &s.email));
    }
    adopt(tx, account)?;
    let existing = tx.table::<Emails>().by_key(&folded(&s.email)).cloned();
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
        private: primary
            && s.private
                .or(existing.as_ref().map(|e| e.primary && e.private))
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
    } else {
        let shown = users::profile(tx, account.id).email;
        if shown.as_deref().is_some_and(|s| same(s, &row.email)) {
            let kept = row.verified.then(|| row.email.clone());
            show(tx, account, kept, now)?;
        }
    }
    tx.table_mut::<Emails>().replace(row)?;
    Ok(())
}

pub(crate) fn forget(tx: &mut TxMut<'_>, user_id: i64) {
    tx.table_mut::<Emails>().remove_children(user_id);
}
