use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::header::CONTENT_TYPE;
use hubdouble_auth::Actor;
use hubdouble_git::{Commit, Git, ObjectData, ObjectId, ObjectKind, Signature, SignatureState};
use hubdouble_model::node_id::{self, Part};
use hubdouble_model::{Account, ApiError, FieldError, Repo, Timestamp};
use hubdouble_render::{SimpleUser, Urls};
use hubdouble_rest::{Ctx, GithubMedia, Reply, Vnd, accept_header, ranked};
use hubdouble_store::{Accounts, Repos, Tx};
use serde::Serialize;

use crate::data::RAW;

const BASE64_LINE: usize = 60;

pub(crate) struct Links {
    pub api: String,
    pub web: String,
}

impl Links {
    pub fn new(tx: &Tx, urls: &Urls, repo: &Repo) -> Result<Links, ApiError> {
        let owner = tx
            .table::<Accounts>()
            .get(repo.owner_id)
            .ok_or_else(ApiError::not_found)?;
        let full_name = format!("{}/{}", owner.login, repo.name);
        Ok(Links {
            api: format!("{}/repos/{full_name}", urls.api),
            web: format!("{}/{full_name}", urls.web),
        })
    }

    pub fn of(ctx: &Ctx<'_>) -> Result<Links, ApiError> {
        Links::new(ctx.tx(), ctx.urls(), ctx.repo()?)
    }

    pub fn object(&self, kind: ObjectKind, id: ObjectId) -> String {
        let dir = match kind {
            ObjectKind::Blob => "blobs",
            ObjectKind::Tree => "trees",
            ObjectKind::Commit => "commits",
            ObjectKind::Tag => "tags",
        };
        format!("{}/git/{dir}/{id}", self.api)
    }
}

pub(crate) fn kind_name(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Blob => "blob",
        ObjectKind::Tree => "tree",
        ObjectKind::Commit => "commit",
        ObjectKind::Tag => "tag",
    }
}

fn object_prefix(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Blob => "B",
        ObjectKind::Tree => "TR",
        ObjectKind::Commit => "C",
        ObjectKind::Tag => "TA",
    }
}

pub(crate) fn object_node_id(kind: ObjectKind, repo_id: i64, id: ObjectId) -> String {
    node_id::encode(
        object_prefix(kind),
        &[Part::Int(0), Part::Int(repo_id), Part::Str(id.to_string())],
    )
}

pub(crate) fn ref_node_id(repo_id: i64, name: &str) -> String {
    node_id::encode(
        "REF",
        &[Part::Int(0), Part::Int(repo_id), Part::Str(name.to_owned())],
    )
}

/// Base64 in lines of 60 characters, each ending in a newline, as GitHub writes the `content`
/// of a blob or a file.
#[must_use]
pub fn wrapped_base64(data: &[u8]) -> String {
    let encoded = STANDARD.encode(data);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / BASE64_LINE + 1);
    for line in encoded.as_bytes().chunks(BASE64_LINE) {
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    out
}

/// Decodes base64 that may hold whitespace and line breaks, as a client sends a blob or file;
/// `None` when it is not base64.
#[must_use]
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD.decode(compact).ok()
}

pub(crate) fn accepts(ctx: &Ctx<'_>, name: &str) -> bool {
    accept_header(ctx.headers()).is_some_and(|accept| names(ctx, &accept, name))
}

fn names(ctx: &Ctx<'_>, accept: &str, name: &str) -> bool {
    GithubMedia::of(accept, Vnd::of(ctx.operation_id()))
        .is_some_and(|media| media.params().any(|param| param == name))
}

pub(crate) fn accepted_type(ctx: &Ctx<'_>, name: &str) -> Option<String> {
    let accept = accept_header(ctx.headers())?;
    names(ctx, &accept, name).then(|| {
        let mut joined = String::new();
        for range in ranked(&accept) {
            if !joined.is_empty() {
                joined.push(',');
            }
            joined.push_str(range.media);
        }
        joined.push_str("; charset=utf-8");
        joined
    })
}

pub(crate) fn typed_reply(content_type: &str, body: impl Into<Vec<u8>>) -> Result<Reply, ApiError> {
    Reply::raw(RAW, body.into()).header(CONTENT_TYPE, content_type)
}

/// The range a diff or patch answer shows: the base commit (none for the empty tree), the head
/// commit, and the commits of the range, oldest first.
pub type TextRange = (Option<ObjectId>, ObjectId, Vec<ObjectId>);

/// The `application/vnd.github.diff` or `.patch` answer for the `range` of repository `repo`
/// when the request accepts one of those media types; `None`, without calling `range`, when
/// it accepts neither.
#[must_use]
pub fn text_reply(
    ctx: &Ctx<'_>,
    repo: i64,
    range: impl FnOnce() -> Result<TextRange, ApiError>,
) -> Option<Result<Reply, ApiError>> {
    let (diff, content_type) = [true, false].into_iter().find_map(|diff| {
        Some((
            diff,
            accepted_type(ctx, if diff { "diff" } else { "patch" })?,
        ))
    })?;
    let (git, tx) = (ctx.git(), ctx.tx());
    Some(range().and_then(|(base, head, commits)| {
        let text = if diff {
            git.diff(tx, repo, base, head)
        } else {
            git.patch(tx, repo, &commits)
        };
        typed_reply(&content_type, text.map_err(|_| ApiError::not_found())?)
    }))
}

pub(crate) fn unprocessable(resource: &str, field: &str, message: &str) -> ApiError {
    ApiError::unprocessable(message).with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: Some(message.to_owned()),
        value: None,
    })
}

pub(crate) fn parse_oid(text: &str) -> Option<ObjectId> {
    text.parse().ok()
}

pub(crate) fn sender(actor: &Actor) -> Result<&Arc<Account>, ApiError> {
    actor
        .account()
        .ok_or_else(|| ApiError::forbidden("Resource not accessible by integration"))
}

pub(crate) fn signature_of(account: &Account, time: Timestamp) -> Signature {
    Signature {
        name: account
            .name
            .clone()
            .unwrap_or_else(|| account.login.clone()),
        email: account.email.clone().unwrap_or_else(|| {
            format!("{}+{}@users.noreply.github.com", account.id, account.login)
        }),
        time,
        offset_minutes: 0,
    }
}

/// The account GitHub links a commit email to: the account with that email, or the login
/// of a `users.noreply.github.com` address.
#[must_use]
pub fn account_by_email<'t>(tx: &'t Tx, email: &str) -> Option<&'t Arc<Account>> {
    let local = email.strip_suffix("@users.noreply.github.com");
    let login = local.map(|l| l.split_once('+').map_or(l, |(_, login)| login));
    tx.table::<Accounts>().iter().find(|a| {
        a.email
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(email))
            || login.is_some_and(|l| a.login.eq_ignore_ascii_case(l))
    })
}

pub(crate) fn network_repo<'t>(tx: &'t Tx, repo: &Repo, owner: &str) -> Option<&'t Arc<Repo>> {
    let account = tx.table::<Accounts>().by_login(owner)?;
    let repos = tx.table::<Repos>();
    let root = repos.root(repo.id);
    repos
        .children(account.id)
        .find(|r| repos.root(r.id) == root)
}

pub(crate) fn commit_at(
    git: &Git,
    tx: &Tx,
    repo: i64,
    rev: &str,
) -> Option<(ObjectId, Arc<Commit>)> {
    let object = git.expression(tx, repo, rev).ok()?;
    let id = git.peel_to_commit(tx, repo, object.id).ok()?;
    match git.object(tx, repo, id).ok()?.data {
        ObjectData::Commit(c) => Some((id, c)),
        _ => None,
    }
}

pub(crate) fn commit_or_prefix(
    git: &Git,
    tx: &Tx,
    repo: i64,
    rev: &str,
) -> Option<(ObjectId, Arc<Commit>)> {
    let named = |name: &str| {
        let name = if name == "@" { "HEAD" } else { name };
        commit_at(git, tx, repo, name).or_else(|| {
            let id = git.short_commit(tx, repo, name)?;
            commit_at(git, tx, repo, &id.to_string())
        })
    };
    if let Some(found) = named(rev) {
        return Some(found);
    }
    let start = rev.find(['~', '^'])?;
    let mut found = named(&rev[..start])?;
    let mut rest = &rev[start..];
    while let Some(op) = rest.chars().next() {
        if op != '~' && op != '^' {
            return None;
        }
        if let Some(peel) = rest.strip_prefix("^{") {
            let end = peel.find('}')?;
            if !matches!(&peel[..end], "" | "commit") {
                return None;
            }
            rest = &peel[end + 1..];
            continue;
        }
        let digits = rest[1..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(rest.len(), |end| end + 1);
        let count: usize = match &rest[1..digits] {
            "" => 1,
            number => number.parse().ok()?,
        };
        rest = &rest[digits..];
        let steps = if op == '~' {
            count
        } else {
            usize::from(count > 0)
        };
        let parent = if op == '~' {
            0
        } else {
            count.saturating_sub(1)
        };
        for _ in 0..steps {
            let id = *found.1.parents.get(parent)?;
            found = commit_at(git, tx, repo, &id.to_string())?;
        }
    }
    Some(found)
}

#[derive(Serialize)]
pub(crate) struct GitPerson {
    pub name: String,
    pub email: String,
    pub date: Timestamp,
}

impl From<&Signature> for GitPerson {
    fn from(s: &Signature) -> GitPerson {
        GitPerson {
            name: s.name.clone(),
            email: s.email.clone(),
            date: s.time,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Verification {
    pub verified: bool,
    pub reason: &'static str,
    pub signature: Option<String>,
    pub payload: Option<String>,
    pub verified_at: Option<Timestamp>,
}

impl Verification {
    pub fn of_commit(git: &Git, repo: i64, id: ObjectId, commit: &Commit) -> Verification {
        let state = git.verification(commit);
        let node = git.signature(repo, id, commit);
        let verified = state == SignatureState::Valid;
        Verification {
            verified,
            reason: state.as_str(),
            signature: node.as_ref().map(|n| n.signature.clone()),
            payload: node.map(|n| n.payload),
            verified_at: verified.then_some(commit.committer.time),
        }
    }

    pub fn unsigned() -> Verification {
        Verification {
            verified: false,
            reason: SignatureState::Unsigned.as_str(),
            signature: None,
            payload: None,
            verified_at: None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ObjectLink {
    pub sha: ObjectId,
    pub url: String,
}

#[derive(Serialize)]
pub(crate) struct ParentLink {
    pub sha: ObjectId,
    pub url: String,
    pub html_url: String,
}

pub(crate) fn user_of(tx: &Tx, urls: &Urls, s: &Signature) -> Option<SimpleUser> {
    account_by_email(tx, &s.email).map(|a| SimpleUser::new(urls, a))
}

#[cfg(test)]
mod tests {
    use hubdouble_git::{ObjectId, ObjectKind};

    use super::object_node_id;

    #[test]
    fn a_tag_object_node_id_has_the_prefix_github_gives_it() {
        // Given the tag object of v2.45.0 in git/git (repository 36502)
        let tag = "8be58deda2ccce7d036072ec34439f9fad88204f"
            .parse::<ObjectId>()
            .unwrap();

        // When its node ID is encoded
        let node = object_node_id(ObjectKind::Tag, 36_502, tag);

        // Then it starts with TA_, as live `gh api repos/git/git/git/tags/8be58de...` answered on 2026-12-03
        assert!(node.starts_with("TA_"), "{node}");
    }
}
