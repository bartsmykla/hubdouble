use std::sync::Arc;

use http::StatusCode;
use http::header::LOCATION;
use hubdouble_model::{ApiError, FieldError, Timestamp};
use hubdouble_rest::{Ctx, PageLimit, Reply};
use hubdouble_store::{Accounts, TxMut};
use serde_json::{Map, Value};

use crate::access::{caller, find, own, writer};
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

fn public_flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

fn description(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

fn render(ctx: &Ctx<'_>, gist: &Gist, revision: Option<&Revision>) -> Result<Reply, ApiError> {
    let view = View {
        tx: ctx.tx(),
        urls: ctx.urls(),
    };
    Reply::json(&view.gist(gist, revision, true))
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner_id = writer(ctx)?.id;
    let body: Map<String, Value> = ctx.body()?;
    let entries = body
        .get("files")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, file)| (name.as_str(), file.get("content").and_then(Value::as_str)));
    let files = new_files(entries)?;
    let new = NewGist {
        owner_id,
        public: public_flag(body.get("public")),
        description: description(body.get("description")),
        files,
        at: ctx.now(),
    };
    let gist = insert(ctx.tx_mut()?, None, new)?;
    let reply = render(ctx, &gist, None)?;
    let url = format!("{}/gists/{}", ctx.urls().api, gist.key);
    reply.status(StatusCode::CREATED).header(LOCATION, &url)
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let gist = find(ctx.tx(), ctx.param("gist_id")?)?;
    render(ctx, gist, None)
}

fn rename(files: &mut Files, from: &str, to: &str, file: Arc<File>) -> Result<(), ApiError> {
    if from != to && files.contains_key(to) {
        return Err(
            ApiError::unprocessable("Validation Failed").with_error(FieldError {
                resource: "Gist".to_owned(),
                field: "files".to_owned(),
                code: "already_exists".to_owned(),
                message: None,
                value: None,
            }),
        );
    }
    files.insert(to.to_owned(), file);
    Ok(())
}

/// Applies the `files` of an update to `files`: `null`, an object without `content` and
/// `filename`, or blank content deletes a file, `filename` renames it, and a new name adds one.
pub(crate) fn edit(files: &mut Files, changes: &Map<String, Value>) -> Result<(), ApiError> {
    for (name, change) in changes {
        let Some(change) = change.as_object() else {
            files.remove(name);
            continue;
        };
        let content = change.get("content").and_then(Value::as_str);
        let filename = change.get("filename").and_then(Value::as_str);
        let old = files.remove(name);
        if (content.is_none() && filename.is_none()) || content.is_some_and(blank) {
            continue;
        }
        let file = match (content, old) {
            (Some(c), _) => Arc::new(File::new(c)),
            (None, Some(old)) => old,
            (None, None) => continue,
        };
        rename(files, name, filename.unwrap_or(name), file)?;
    }
    if files.is_empty() {
        Err(missing_files())
    } else {
        Ok(())
    }
}

fn same(a: &Files, b: &Files) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((n, f), (m, g))| n == m && f.blob == g.blob)
}

pub(crate) fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let gist = own(ctx, ctx.param("gist_id")?)?;
    let body: Map<String, Value> = ctx.body()?;
    let changes = body.get("files").and_then(Value::as_object);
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
    let mut files = Files::clone(&latest.files);
    if let Some(changes) = changes {
        edit(&mut files, changes)?;
    }
    let now = ctx.now();
    let mut updated = Gist::clone(&gist);
    if body.contains_key("description") {
        updated.description = description(body.get("description"));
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
    let gist = own(ctx, ctx.param("gist_id")?)?;
    remove_gist(ctx.tx_mut()?, gist.id);
    Ok(Reply::empty())
}

enum Order {
    Created,
    Updated,
}

fn listing<'t>(
    ctx: &'t Ctx<'_>,
    mut gists: Vec<&'t Arc<Gist>>,
    order: &Order,
    limit: Option<&PageLimit>,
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
    };
    let render = |g: &&'t Arc<Gist>| view.gist(g, None, false);
    match limit {
        Some(limit) => ctx.page_within(limit, &gists, render),
        None => ctx.page(&gists, render),
    }
}

fn public(ctx: &Ctx<'_>) -> Result<Reply, ApiError> {
    let gists: Vec<&Arc<Gist>> = ctx
        .tx()
        .table::<Gists>()
        .iter()
        .filter(|g| g.public)
        .collect();
    listing(ctx, gists, &Order::Updated, Some(&PUBLIC))
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Some(user) = caller(ctx).map(|u| u.id) else {
        return public(ctx);
    };
    let gists: Vec<&Arc<Gist>> = ctx.tx().table::<Gists>().children(user).collect();
    listing(ctx, gists, &Order::Created, None)
}

pub(crate) fn list_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    public(ctx)
}

pub(crate) fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let user = tx
        .table::<Accounts>()
        .by_login(ctx.param("username")?)
        .map(|a| a.id)
        .ok_or_else(|| ApiError::not_found().with_docs(USER_DOCS))?;
    let own = caller(ctx).is_some_and(|c| c.id == user);
    let gists: Vec<&Arc<Gist>> = tx
        .table::<Gists>()
        .children(user)
        .filter(|g| own || g.public)
        .collect();
    listing(ctx, gists, &Order::Created, None)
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
    listing(ctx, gists, &Order::Created, None)
}

pub(crate) fn list_commits(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let gist = find(tx, ctx.param("gist_id")?)?;
    let revisions: Vec<&Arc<Revision>> = tx.table::<Revisions>().children(gist.id).rev().collect();
    let view = View {
        tx,
        urls: ctx.urls(),
    };
    ctx.page(&revisions, |r| view.commit(gist, r))
}

pub(crate) fn get_revision(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let gist = find(tx, ctx.param("gist_id")?)?;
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
