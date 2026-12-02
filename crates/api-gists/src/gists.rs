use std::sync::Arc;

use http::StatusCode;
use http::header::{LINK, LOCATION};
use hubdouble_model::{ApiError, FieldError, Timestamp};
use hubdouble_rest::{Ctx, GithubMedia, PageLimit, Reply, Vnd, accept_header};
use hubdouble_store::{Accounts, TxMut};
use serde_json::{Map, Value};

use crate::access::{caller, find, own, reads_secret_of, writer};
use crate::rows::{
    File, Files, Gist, GistStars, Gists, Revision, Revisions, gist_key, remove_gist,
};
use crate::view::View;

const SINCE_DOCS: &str = "https://docs.github.com/v3/gists/#parameters";
const USER_DOCS: &str = "https://docs.github.com/rest/gists/gists#list-gists-for-a-user";

/// GitHub serves 3000 public gists: page 31 of 100 answers `422` (live `gists/public`, 2026-12-02).
const PUBLIC: PageLimit = PageLimit {
    results: 3000,
    lookahead: 0,
    message: "In order to keep the API fast for everyone, pagination is limited for this resource.",
    documentation_url: "https://docs.github.com/v3/#pagination",
    before_overflow: true,
};

pub(crate) fn missing_files() -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Gist".to_owned(),
        field: "files".to_owned(),
        code: "missing_field".to_owned(),
        message: None,
        value: None,
    })
}

fn blank(content: &str) -> bool {
    content.trim().is_empty()
}

/// The files of a create: an entry without content, or with blank content, carries no file
/// (0xGosu/herdr-auto-pilot issue 338), and a file without a name gets `gistfileN.txt`.
pub(crate) fn new_files<'v>(
    entries: impl IntoIterator<Item = (&'v str, Option<&'v str>)>,
) -> Result<Files, ApiError> {
    let mut files = Files::new();
    let mut unnamed = 0;
    for (name, content) in entries {
        let Some(content) = content.filter(|c| !blank(c)) else {
            continue;
        };
        let name = if name.is_empty() {
            unnamed += 1;
            format!("gistfile{unnamed}.txt")
        } else {
            name.to_owned()
        };
        files.insert(name, Arc::new(File::new(content)));
    }
    if files.is_empty() {
        Err(missing_files())
    } else {
        Ok(files)
    }
}

pub(crate) struct NewGist {
    pub(crate) owner_id: i64,
    pub(crate) public: bool,
    pub(crate) description: Option<String>,
    pub(crate) files: Files,
    pub(crate) at: Timestamp,
}

/// Stores a gist with its first revision.
pub(crate) fn insert(
    tx: &mut TxMut<'_>,
    key: Option<String>,
    new: NewGist,
) -> Result<Arc<Gist>, ApiError> {
    let id = tx.next_id();
    let key = key.unwrap_or_else(|| gist_key(id));
    if tx.table::<Gists>().by_key(&key).is_some() {
        return Err(ApiError::unprocessable("A gist with this ID exists"));
    }
    let mut gist = Gist::new(id, key, new.owner_id, new.at);
    gist.public = new.public;
    gist.description = new.description;
    let gist = tx
        .table_mut::<Gists>()
        .insert(gist)
        .map_err(|_| ApiError::unprocessable("A gist with this ID exists"))?;
    let revision = Revision::new(tx.next_id(), id, None, new.owner_id, new.at, new.files);
    tx.table_mut::<Revisions>()
        .insert(revision)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(gist)
}

/// `public` as the request description gives it: a boolean or the string `true` or `false`.
fn public_flag(value: Option<&Value>) -> Result<bool, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        Some(other) => Err(ApiError::unprocessable(format!(
            "Invalid request.\n\nFor 'properties/public', {other} is not one of the allowed values."
        ))),
    }
}

/// `description` of a request: a string, `None` for `null`, and `422` for another type.
fn description(value: Option<&Value>) -> Result<Option<String>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(invalid("description", other)),
    }
}

/// Whether `Accept` names `application/vnd.github.base64+json`, which live GitHub answers with
/// each file's content in base64 and `encoding: base64` (`gh api -H 'Accept:
/// application/vnd.github.base64+json' gists/6cad326836d38bd3a7ae`, 2026-12-02).
fn wants_base64(ctx: &Ctx<'_>) -> bool {
    accept_header(ctx.headers()).is_some_and(|accept| {
        GithubMedia::of(&accept, Vnd::of(ctx.operation_id()))
            .is_some_and(|media| media.params().any(|name| name == "base64"))
    })
}

/// A single gist with `Last-Modified` at its `updated_at`, so `If-Modified-Since` answers
/// `304` as live reads of a gist, a revision and a commit list do (2026-12-02).
fn render(ctx: &Ctx<'_>, gist: &Gist, revision: Option<&Revision>) -> Result<Reply, ApiError> {
    let view = View {
        tx: ctx.tx(),
        urls: ctx.urls(),
        base64: wants_base64(ctx),
    };
    Ok(Reply::json(&view.gist(gist, revision, true))?.modified(gist.updated_at))
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner_id = writer(ctx)?.id;
    let body: Map<String, Value> = ctx.body()?;
    let files = files_object(&body)?
        .ok_or_else(|| ApiError::unprocessable("Invalid request.\n\n\"files\" wasn't supplied."))?;
    let mut entries = Vec::new();
    for (name, file) in files {
        let file = file.as_object().ok_or_else(|| invalid("files", file))?;
        let content = text(file, "content")?.ok_or_else(|| {
            ApiError::unprocessable("Invalid request.\n\n\"content\" wasn't supplied.")
        })?;
        entries.push((name.as_str(), Some(content)));
    }
    let files = new_files(entries)?;
    let new = NewGist {
        owner_id,
        public: public_flag(body.get("public"))?,
        description: description(body.get("description"))?,
        files,
        at: ctx.now(),
    };
    let gist = insert(ctx.tx_mut()?, None, new)?;
    let reply = render(ctx, &gist, None)?;
    let url = format!("{}/gists/{}", ctx.urls().api, gist.key);
    reply.status(StatusCode::CREATED).header(LOCATION, &url)
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let gist = find(ctx)?;
    render(ctx, gist, None)
}

fn already_exists() -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Gist".to_owned(),
        field: "files".to_owned(),
        code: "already_exists".to_owned(),
        message: None,
        value: None,
    })
}

fn invalid(field: &str, value: &Value) -> ApiError {
    ApiError::unprocessable(format!(
        "Invalid request.\n\nFor 'properties/{field}', {value} is not a {}.",
        if field == "files" { "object" } else { "string" }
    ))
}

/// A string field of a file, `None` when it is absent or `null`, and `422` for another type, as
/// the request description gives `content` and `filename` the type string.
fn text<'v>(file: &'v Map<String, Value>, field: &str) -> Result<Option<&'v str>, ApiError> {
    match file.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(invalid(field, other)),
    }
}

/// The `files` of a request as an object, `None` when absent.
fn files_object(body: &Map<String, Value>) -> Result<Option<&Map<String, Value>>, ApiError> {
    match body.get("files") {
        None => Ok(None),
        Some(Value::Object(files)) => Ok(Some(files)),
        Some(other) => Err(invalid("files", other)),
    }
}

/// The files of `old` after the `files` of an update. Each key names a file of `old`, so one
/// update renames a file onto the name of another that it deletes in any order: `null`, an
/// object without `content` and `filename`, or blank content deletes a file, `filename`
/// renames it, and a new name with content adds one.
pub(crate) fn edit(old: &Files, changes: &Map<String, Value>) -> Result<Files, ApiError> {
    let mut files: Files = old
        .iter()
        .filter(|(name, _)| !changes.contains_key(*name))
        .map(|(name, file)| (name.clone(), Arc::clone(file)))
        .collect();
    let mut placed = Vec::new();
    for (name, change) in changes {
        let change = match change {
            Value::Null => continue,
            Value::Object(change) => change,
            other => return Err(invalid("files", other)),
        };
        let content = match change.get("content") {
            Some(Value::Null) => return Err(invalid("content", &Value::Null)),
            _ => text(change, "content")?,
        };
        let filename = text(change, "filename")?;
        if (content.is_none() && filename.is_none()) || content.is_some_and(blank) {
            continue;
        }
        let file = match (content, old.get(name)) {
            (Some(c), _) => Arc::new(File::new(c)),
            (None, Some(file)) => Arc::clone(file),
            (None, None) => continue,
        };
        placed.push((filename.unwrap_or(name), file));
    }
    for (name, file) in placed {
        if files.insert(name.to_owned(), file).is_some() {
            return Err(already_exists());
        }
    }
    if files.is_empty() {
        Err(missing_files())
    } else {
        Ok(files)
    }
}

fn same(a: &Files, b: &Files) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((n, f), (m, g))| n == m && f.blob == g.blob)
}

pub(crate) fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let gist = own(ctx)?;
    let body: Map<String, Value> = ctx.body()?;
    let changes = files_object(&body)?;
    let new_description = description(body.get("description"))?;
    if !body.contains_key("description") && changes.is_none() {
        return Err(missing_files());
    }
    let latest = ctx
        .tx()
        .table::<Revisions>()
        .children(gist.id)
        .next_back()
        .cloned()
        .ok_or_else(|| ApiError::internal("a gist without a revision"))?;
    let files = match changes {
        Some(changes) => edit(&latest.files, changes)?,
        None => Files::clone(&latest.files),
    };
    let now = ctx.now();
    let mut updated = Gist::clone(&gist);
    if body.contains_key("description") {
        updated.description = new_description;
    }
    updated.updated_at = now;
    let tx = ctx.tx_mut()?;
    if !same(&files, &latest.files) {
        let id = tx.next_id();
        let revision = Revision::new(id, gist.id, Some(&latest), gist.owner_id, now, files);
        tx.table_mut::<Revisions>()
            .insert(revision)
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    tx.table_mut::<Gists>()
        .replace(updated.clone())
        .map_err(|e| ApiError::internal(e.to_string()))?;
    render(ctx, &updated, None)
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let gist = own(ctx)?;
    remove_gist(ctx.tx_mut()?, gist.id);
    Ok(Reply::empty())
}

enum Order {
    Created,
    Updated,
}

enum Paging {
    All,
    Public,
    PublicWithoutLast,
}

fn listing<'t>(
    ctx: &'t Ctx<'_>,
    mut gists: Vec<&'t Arc<Gist>>,
    order: &Order,
    paging: &Paging,
) -> Result<Reply, ApiError> {
    if let Some(since) = ctx.since(SINCE_DOCS)? {
        gists.retain(|g| since.admits(g.updated_at));
    }
    match order {
        Order::Created => gists.sort_unstable_by_key(|g| std::cmp::Reverse((g.created_at, g.id))),
        Order::Updated => gists.sort_unstable_by_key(|g| std::cmp::Reverse((g.updated_at, g.id))),
    }
    let view = View {
        tx: ctx.tx(),
        urls: ctx.urls(),
        base64: false,
    };
    let render = |g: &&'t Arc<Gist>| view.gist(g, None, false);
    match paging {
        Paging::All => ctx.page(&gists, render),
        Paging::Public => ctx.page_within(&PUBLIC, &gists, render),
        Paging::PublicWithoutLast => {
            let page = ctx.page_params_within(&PUBLIC)?;
            let shown = &gists[..gists.len().min(PUBLIC.results)];
            let start = (page.page - 1)
                .saturating_mul(page.per_page)
                .min(shown.len());
            let end = start.saturating_add(page.per_page).min(shown.len());
            let rendered: Vec<_> = shown[start..end].iter().map(render).collect();
            let reply = Reply::json(&rendered)?;
            let last = shown.len().div_ceil(page.per_page).max(1);
            let mut rels = Vec::with_capacity(3);
            if page.page > 1 {
                rels.push(((page.page - 1).min(last), "prev"));
            }
            if page.page < last {
                rels.push((page.page + 1, "next"));
            }
            if page.page > 1 {
                rels.push((1, "first"));
            }
            if rels.is_empty() {
                Ok(reply)
            } else {
                reply.header(LINK, &ctx.links(&rels))
            }
        }
    }
}

/// The public gists. `GET /gists/public` links no `last` page, as live
/// `gists/public?per_page=99&page=29` links only `prev`, `next` and `first`, while an anonymous
/// `GET /gists?per_page=99` links `last` (2026-12-02); both link page 31 of 99, which answers
/// `422`, as live GitHub does.
fn public(ctx: &Ctx<'_>, paging: &Paging) -> Result<Reply, ApiError> {
    let gists: Vec<&Arc<Gist>> = ctx
        .tx()
        .table::<Gists>()
        .iter()
        .filter(|g| g.public)
        .collect();
    listing(ctx, gists, &Order::Updated, paging)
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Some(user) = caller(ctx).map(|u| u.id) else {
        return public(ctx, &Paging::Public);
    };
    let secret = reads_secret_of(ctx, user);
    let gists: Vec<&Arc<Gist>> = ctx
        .tx()
        .table::<Gists>()
        .children(user)
        .filter(|g| secret || g.public)
        .collect();
    listing(ctx, gists, &Order::Created, &Paging::All)
}

pub(crate) fn list_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    public(ctx, &Paging::PublicWithoutLast)
}

pub(crate) fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let user = tx
        .table::<Accounts>()
        .by_login(ctx.param("username")?)
        .map(|a| a.id)
        .ok_or_else(|| ApiError::not_found().with_docs(USER_DOCS))?;
    let secret = reads_secret_of(ctx, user);
    let gists: Vec<&Arc<Gist>> = tx
        .table::<Gists>()
        .children(user)
        .filter(|g| secret || g.public)
        .collect();
    listing(ctx, gists, &Order::Created, &Paging::All)
}

pub(crate) fn list_starred(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = crate::access::signed_in(ctx)?.id;
    let tx = ctx.tx();
    let gists_table = tx.table::<Gists>();
    let gists: Vec<&Arc<Gist>> = tx
        .table::<GistStars>()
        .children(user)
        .filter_map(|s| gists_table.get(s.gist_id))
        .collect();
    listing(ctx, gists, &Order::Created, &Paging::All)
}

pub(crate) fn list_commits(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let gist = find(ctx)?;
    let revisions: Vec<&Arc<Revision>> = tx.table::<Revisions>().children(gist.id).rev().collect();
    let view = View {
        tx,
        urls: ctx.urls(),
        base64: false,
    };
    Ok(ctx
        .page(&revisions, |r| view.commit(gist, r))?
        .modified(gist.updated_at))
}

pub(crate) fn get_revision(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let gist = find(ctx)?;
    let sha = ctx.param("sha")?;
    let revision = tx
        .table::<Revisions>()
        .by_key(&crate::rows::revision_key(gist.id, sha))
        .ok_or_else(|| {
            ApiError::unprocessable(format!("No commit found for SHA: {sha}"))
                .with_docs("https://docs.github.com/rest/gists/gists#get-a-gist-revision")
        })?;
    render(ctx, gist, Some(revision))
}
