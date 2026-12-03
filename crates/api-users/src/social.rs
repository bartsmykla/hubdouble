use std::collections::HashSet;

use http::StatusCode;
use hubdouble_model::{ApiError, FieldError, Requirement};
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Entity, Rows, Tx, TxMut};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::followers::listed;
use crate::users::{PROFILE_WRITE, SIGNED_IN, invalid_request, me};

const MAX_ACCOUNTS: usize = 4;

pub(crate) fn register(registry: &mut Registry) {
    registry.handle(
        "users/list-social-accounts-for-authenticated-user",
        SIGNED_IN,
        list,
    );
    registry.handle(
        "users/add-social-account-for-authenticated-user",
        PROFILE_WRITE,
        add,
    );
    registry.handle(
        "users/delete-social-account-for-authenticated-user",
        PROFILE_WRITE,
        delete,
    );
    registry.handle(
        "users/list-social-accounts-for-user",
        Requirement::public(),
        of_user,
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SocialAccount {
    pub(crate) id: i64,
    pub(crate) user_id: i64,
    pub(crate) provider: &'static str,
    pub(crate) url: String,
}

impl Entity for SocialAccount {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![key(self.user_id, &self.url)]
    }
}

pub(crate) type SocialAccounts = Rows<SocialAccount>;

fn key(user_id: i64, url: &str) -> String {
    format!("{user_id} {url}")
}

#[derive(Serialize)]
struct Rendered<'a> {
    provider: &'static str,
    url: &'a str,
}

fn render(a: &SocialAccount) -> Rendered<'_> {
    Rendered {
        provider: a.provider,
        url: &a.url,
    }
}

const NOT_MASTODON: &[&str] = &[
    "tiktok.com",
    "medium.com",
    "threads.net",
    "threads.com",
    "substack.com",
    "pinterest.com",
    "bsky.app",
];

fn provider(url: &Url) -> &'static str {
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return "generic";
    };
    let segments: Vec<&str> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    let site = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("m."))
        .or_else(|| host.strip_prefix("mobile."))
        .unwrap_or(&host);
    let first = segments.first().copied().unwrap_or_default();
    let second = segments.get(1).is_some();
    let handle = |prefix: char| first.len() > 1 && first.starts_with(prefix);
    match site {
        "twitter.com" | "x.com" if !first.is_empty() => "twitter",
        "facebook.com" if !first.is_empty() => "facebook",
        "instagram.com" if !first.is_empty() => "instagram",
        "twitch.tv" if !first.is_empty() => "twitch",
        "linkedin.com" if matches!(first, "in" | "company") && second => "linkedin",
        "reddit.com" if matches!(first, "user" | "u") && second => "reddit",
        "npmjs.com" if handle('~') => "npm",
        "youtube.com" if handle('@') || matches!(first, "c" | "channel" | "user") && second => {
            "youtube"
        }
        _ if host == "bsky.app" && first == "profile" && second => "bluesky",
        _ if segments.len() == 1 && handle('@') && !NOT_MASTODON.contains(&site) => "mastodon",
        _ => "generic",
    }
}

fn refused(code: &str, url: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "SocialAccount".to_owned(),
        field: "account_urls".to_owned(),
        code: code.to_owned(),
        message: None,
        value: Some(Value::from(url)),
    })
}

fn too_many(url: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "SocialAccount".to_owned(),
        field: "account_urls".to_owned(),
        code: "custom".to_owned(),
        message: Some(format!(
            "You can add up to {MAX_ACCOUNTS} links to social accounts on your profile"
        )),
        value: Some(Value::from(url)),
    })
}

fn named(ctx: &Ctx<'_>) -> Result<Vec<String>, ApiError> {
    let Value::Object(mut body) = ctx.body::<Value>()? else {
        return Err(invalid_request("The body is not an object."));
    };
    match body.remove("account_urls") {
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => Ok(s.trim().to_owned()),
                _ => Err(invalid_request("A social account URL is not a string.")),
            })
            .collect(),
        Some(_) => Err(invalid_request("\"account_urls\" is not an array.")),
        None => Err(invalid_request("\"account_urls\" wasn't supplied.")),
    }
}

fn parse(text: &str) -> Result<Url, ApiError> {
    Url::parse(text)
        .ok()
        .filter(|u| {
            !text
                .chars()
                .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
                && matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some()
                && text
                    .get(u.scheme().len()..)
                    .and_then(|rest| rest.strip_prefix("://"))
                    .is_some_and(|authority| !authority.is_empty() && !authority.starts_with('/'))
                && uri_characters(text)
                && authority_well_formed(text)
                && text.matches('#').count() <= 1
                && escapes_whole(text)
        })
        .ok_or_else(|| refused("invalid", text))
}

fn authority_well_formed(text: &str) -> bool {
    let rest = text.find("://").map_or(text, |at| &text[at + 3..]);
    let (authority, after) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let (userinfo, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    !after.contains(['[', ']'])
        && !userinfo.contains(['[', ']', '@'])
        && (!host.contains(['[', ']']) || host.starts_with('['))
}

const URI_MARKS: &str = "-._~:/?#[]@!$&'()*+,;=%";

fn uri_characters(text: &str) -> bool {
    text.chars()
        .all(|c| !c.is_ascii() || c.is_ascii_alphanumeric() || URI_MARKS.contains(c))
}

fn escapes_whole(text: &str) -> bool {
    text.match_indices('%').all(|(at, _)| {
        text.as_bytes()
            .get(at + 1..at + 3)
            .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    })
}

fn held(tx: &Tx, user_id: i64) -> Vec<&SocialAccount> {
    tx.table::<SocialAccounts>()
        .children(user_id)
        .map(AsRef::as_ref)
        .collect()
}

fn add_links(
    tx: &mut TxMut<'_>,
    user_id: i64,
    urls: Vec<String>,
) -> Result<Vec<SocialAccount>, ApiError> {
    let mut seen = HashSet::new();
    let mut wanted = Vec::with_capacity(urls.len());
    for text in urls {
        let parsed = parse(&text)?;
        if tx
            .table::<SocialAccounts>()
            .by_key(&key(user_id, &text))
            .is_some()
        {
            return Err(refused("already_exists", &text));
        }
        if seen.insert(text.clone()) {
            wanted.push((provider(&parsed), text));
        }
    }
    let count = tx.table::<SocialAccounts>().children(user_id).count();
    if let Some((_, over)) = wanted.get(MAX_ACCOUNTS.saturating_sub(count)) {
        return Err(too_many(over));
    }
    let mut added = Vec::with_capacity(wanted.len());
    for (provider, url) in wanted {
        let row = SocialAccount {
            id: tx.next_id(),
            user_id,
            provider,
            url,
        };
        tx.table_mut::<SocialAccounts>().insert(row.clone())?;
        added.push(row);
    }
    Ok(added)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = me(ctx)?.id;
    ctx.page(&held(ctx.tx(), id), |a| render(a))
}

fn of_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = listed(ctx.tx(), ctx.param("username")?)?;
    ctx.page(&held(ctx.tx(), id), |a| render(a))
}

fn add(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let urls = named(ctx)?;
    let added = add_links(ctx.tx_mut()?, user.id, urls)?;
    let rendered: Vec<Rendered<'_>> = added.iter().map(render).collect();
    Ok(Reply::json(&rendered)?.status(StatusCode::CREATED))
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = me(ctx)?;
    let urls = named(ctx)?;
    for url in &urls {
        parse(url)?;
    }
    let tx = ctx.tx_mut()?;
    let mut doomed = Vec::with_capacity(urls.len());
    for url in &urls {
        let row = tx
            .table::<SocialAccounts>()
            .by_key(&key(user.id, url))
            .ok_or_else(ApiError::not_found)?;
        doomed.push(row.id);
    }
    tx.table_mut::<SocialAccounts>().remove_all(doomed);
    Ok(Reply::empty())
}

pub(crate) fn forget(tx: &mut TxMut<'_>, user_id: i64) {
    tx.table_mut::<SocialAccounts>().remove_children(user_id);
}

pub(crate) fn seed(tx: &mut TxMut<'_>, user_id: i64, url: &str) -> Result<(), ApiError> {
    let url = url.trim();
    if tx
        .table::<SocialAccounts>()
        .by_key(&key(user_id, url))
        .is_some()
    {
        return Ok(());
    }
    add_links(tx, user_id, vec![url.to_owned()]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(text: &str) -> &'static str {
        provider(&Url::parse(text).expect("url"))
    }

    #[test]
    fn brackets_pass_only_around_an_ip_literal_host() {
        // Given links with brackets around an IPv6 host, in the user part and in the path
        let host = "https://[2001:db8::1]:8080/alice";
        let userinfo = "https://alice[work]@example.com/alice";
        let path = "https://example.com/alice[work]";

        // Then only the host may hold them, as RFC 3986 sections 3.2.1, 3.2.2 and 3.3 say
        assert!(parse(host).is_ok());
        assert!(parse(userinfo).is_err());
        assert!(parse(path).is_err());
    }

    #[test]
    fn the_provider_follows_the_links_that_live_github_names() {
        // Given links of live `users/{username}/social_accounts` answers (2026-12-02) and the
        // description's examples
        let named = [
            ("https://twitter.com/sindresorhus", "twitter"),
            ("https://x.com/kentcdodds", "twitter"),
            ("https://mastodon.social/@sindresorhus", "mastodon"),
            ("https://hachyderm.io/@mitchellh", "mastodon"),
            ("https://bsky.app/profile/danabra.mov", "bluesky"),
            ("https://instagram.com/@wesbos", "instagram"),
            ("https://www.instagram.com/addyist/", "instagram"),
            ("https://www.linkedin.com/in/addyosmani/", "linkedin"),
            ("https://www.linkedin.com/company/github/", "linkedin"),
            ("https://www.youtube.com/@kentcdodds-vids", "youtube"),
            ("https://www.youtube.com/c/AnthonyFu7", "youtube"),
            ("https://www.reddit.com/user/isaacs_/", "reddit"),
            ("https://twitch.tv/ThePrimeagen", "twitch"),
            ("https://npmjs.com/~ljharb", "npm"),
            ("https://facebook.com/GitHub", "facebook"),
            ("https://tangled.org/danabra.mov", "generic"),
            ("https://youtube.com/ThePrimeagen", "generic"),
            ("https://staging.bsky.app/profile/bradfitz.com", "generic"),
            ("https://tiktok.com/@wesbos", "generic"),
            ("https://codetv.dev", "generic"),
        ];

        // Then each gets the provider that GitHub gave it
        for (url, expected) in named {
            assert_eq!(of(url), expected, "{url}");
        }
    }
}
