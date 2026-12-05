use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use http::StatusCode;
use http::header::{LINK, LOCATION};
use hubdouble_model::{Account, ApiError, FieldError, QueryTime, Timestamp};
use hubdouble_rest::{Ctx, GithubMedia, Page, PageLimit, Reply, Vnd, accept_header};
use hubdouble_store::{Accounts, TxMut};
use serde_json::{Map, Value};

use crate::access::{caller, find, own, reads_secret_of, writer};
use crate::rows::{
    File, Files, Gist, GistStars, Gists, Revision, Revisions, gist_key, remove_gist,
};
use crate::view::View;

const SINCE_DOCS: &str = "https://docs.github.com/v3/gists/#parameters";
const USER_DOCS: &str = "https://docs.github.com/rest/gists/gists#list-gists-for-a-user";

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

fn name_unnamed(files: &mut Files, unnamed: Vec<Arc<File>>) {
    let mut n = 0;
    for file in unnamed {
        let name = loop {
            n += 1;
            let name = format!("gistfile{n}.txt");
            if !files.contains_key(&name) {
                break name;
            }
        };
        files.insert(name, file);
    }
}

pub(crate) fn new_files<'v>(
    entries: impl IntoIterator<Item = (&'v str, Option<&'v str>)>,
) -> Result<Files, ApiError> {
    let mut files = Files::new();
    let mut unnamed = Vec::new();
    for (name, content) in entries {
        let Some(content) = content.filter(|c| !blank(c)) else {
            continue;
        };
        let file = Arc::new(File::new(content));
        if name.is_empty() {
            unnamed.push(file);
        } else {
            flat(name)?;
            files.insert(name.to_owned(), file);
        }
    }
    name_unnamed(&mut files, unnamed);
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

pub(crate) fn insert(
    tx: &mut TxMut<'_>,
    key: Option<String>,
    new: NewGist,
) -> Result<Arc<Gist>, ApiError> {
    let mut id = tx.next_id();
    let key = match key {
        Some(key) if tx.table::<Gists>().by_key(&key).is_some() => {
            return Err(ApiError::unprocessable("A gist with this ID exists"));
        }
        Some(key) => key,
        None => loop {
            let key = gist_key(id);
            if tx.table::<Gists>().by_key(&key).is_none() {
                break key;
            }
            id = tx.next_id();
        },
    };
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

fn public_flag(value: Option<&Value>) -> Result<bool, ApiError> {
    match value {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
        Some(other) => Err(ApiError::unprocessable(format!(
            "Invalid request.\n\nFor 'properties/public', {other} is not one of the allowed values."
        ))),
    }
}

fn description(value: Option<&Value>) -> Result<Option<String>, ApiError> {
    match value {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(invalid("description", other)),
    }
}

fn wants_base64(ctx: &Ctx<'_>) -> bool {
    accept_header(ctx.headers()).is_some_and(|accept| {
        GithubMedia::of(&accept, Vnd::of(ctx.operation_id()))
            .is_some_and(|media| media.params().any(|name| name == "base64"))
    })
}

fn render(ctx: &Ctx<'_>, gist: &Gist, revision: Option<&Revision>) -> Result<Reply, ApiError> {
    let view = View {
        tx: ctx.tx(),
        urls: ctx.urls(),
        base64: wants_base64(ctx),
        forks_and_history: ctx.header("x-github-api-version") != Some("2026-03-10"),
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

fn files_error(code: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "Gist".to_owned(),
        field: "files".to_owned(),
        code: code.to_owned(),
        message: None,
        value: None,
    })
}

fn already_exists() -> ApiError {
    files_error("already_exists")
}

fn flat(name: &str) -> Result<(), ApiError> {
    if name.contains('/') {
        Err(files_error("invalid"))
    } else {
        Ok(())
    }
}

fn invalid(field: &str, value: &Value) -> ApiError {
    ApiError::unprocessable(format!(
        "Invalid request.\n\nFor 'properties/{field}', {value} is not a {}.",
        if field == "files" { "object" } else { "string" }
    ))
}

fn text<'v>(file: &'v Map<String, Value>, field: &str) -> Result<Option<&'v str>, ApiError> {
    match file.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(invalid(field, other)),
    }
}

fn files_object(body: &Map<String, Value>) -> Result<Option<&Map<String, Value>>, ApiError> {
    match body.get("files") {
        None => Ok(None),
        Some(Value::Object(files)) => Ok(Some(files)),
        Some(other) => Err(invalid("files", other)),
    }
}

pub(crate) fn edit(old: &Files, changes: &Map<String, Value>) -> Result<Files, ApiError> {
    let mut files: Files = old
        .iter()
        .filter(|(name, _)| !changes.contains_key(*name))
        .map(|(name, file)| (name.clone(), Arc::clone(file)))
        .collect();
    let mut placed = Vec::new();
    for (name, change) in changes {
        let change = match change {
            Value::Null if old.contains_key(name) => continue,
            Value::Null => return Err(missing_files()),
            Value::Object(change) => change,
            other => return Err(invalid("files", other)),
        };
        let content = match change.get("content") {
            Some(Value::Null) => return Err(invalid("content", &Value::Null)),
            _ => text(change, "content")?,
        };
        let filename = text(change, "filename")?;
        let names_a_file = change.contains_key("filename");
        if content.is_none() && !names_a_file {
            if old.contains_key(name) {
                continue;
            }
            return Err(missing_files());
        }
        if content.is_some_and(blank) {
            continue;
        }
        let file = match (content, old.get(name)) {
            (Some(c), _) => Arc::new(File::new(c)),
            (None, Some(file)) => Arc::clone(file),
            (None, None) => return Err(missing_files()),
        };
        placed.push((filename.unwrap_or(name), file));
    }
    let mut unnamed = Vec::new();
    for (name, file) in placed {
        if name.is_empty() {
            unnamed.push(file);
        } else {
            flat(name)?;
            if files.insert(name.to_owned(), file).is_some() {
                return Err(already_exists());
            }
        }
    }
    name_unnamed(&mut files, unnamed);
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RelOrder {
    PrevFirst,
    FirstPrev,
}

fn invalid_since(raw: &str) -> ApiError {
    ApiError::unprocessable(format!(
        "Invalid since parameter: '{raw}'. Must be an ISO 8601 timestamp."
    ))
    .with_docs(SINCE_DOCS)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Scalar,
    List,
    Map,
}

fn since_shape<'c>(ctx: &'c Ctx<'_>) -> Result<Option<&'c str>, ApiError> {
    let mut current = None;
    let mut bracket = None;
    for (name, raw) in ctx.query().iter() {
        let shape = match name {
            "since" => Shape::Scalar,
            "since[]" => Shape::List,
            _ if name.starts_with("since[") => Shape::Map,
            _ => continue,
        };
        if shape == Shape::Scalar {
            bracket = None;
        } else if current.is_some_and(|c| c != shape) {
            return Err(ApiError::bad_request("Malformed request"));
        } else {
            bracket = Some(raw);
        }
        current = Some(shape);
    }
    Ok(bracket)
}

fn since_of(ctx: &Ctx<'_>) -> Result<Option<QueryTime>, ApiError> {
    if let Some(raw) = since_shape(ctx)? {
        return Err(invalid_since(raw));
    }
    let raw = ctx.query().get("since").unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(None);
    }
    ctx.since(SINCE_DOCS).map_err(|_| invalid_since(raw))
}

fn newest_page<'t>(
    page: Page,
    cap: usize,
    since: Option<QueryTime>,
    gists: impl Iterator<Item = &'t Arc<Gist>>,
) -> (Vec<i64>, usize) {
    let keep = page.page.saturating_mul(page.per_page).min(cap);
    let mut newest: BinaryHeap<Reverse<(Timestamp, i64)>> =
        BinaryHeap::with_capacity(keep.min(1024) + 1);
    let mut total = 0;
    for g in gists.filter(|g| since.is_none_or(|s| s.admits(g.updated_at))) {
        total += 1;
        newest.push(Reverse((g.created_at, g.id)));
        if newest.len() > keep {
            newest.pop();
        }
    }
    let mut newest: Vec<(Timestamp, i64)> = newest.into_iter().map(|Reverse(k)| k).collect();
    newest.sort_unstable_by(|a, b| b.cmp(a));
    let start = (page.page - 1)
        .saturating_mul(page.per_page)
        .min(newest.len());
    let shown = newest[start..].iter().map(|(_, id)| *id).collect();
    (shown, total.min(cap))
}

fn render_ids(ctx: &Ctx<'_>, ids: &[i64]) -> Result<Reply, ApiError> {
    let gists = ctx.tx().table::<Gists>();
    let view = View {
        tx: ctx.tx(),
        urls: ctx.urls(),
        base64: false,
        forks_and_history: false,
    };
    let rendered: Vec<_> = ids
        .iter()
        .filter_map(|id| gists.get(*id))
        .map(|g| view.gist(g, None, false))
        .collect();
    Reply::json(&rendered)
}

fn listing<'t>(
    ctx: &'t Ctx<'_>,
    gists: impl Iterator<Item = &'t Arc<Gist>>,
) -> Result<Reply, ApiError> {
    let since = since_of(ctx)?;
    let page = ctx.page_params()?;
    let (shown, total) = newest_page(page, usize::MAX, since, gists);
    let reply = render_ids(ctx, &shown)?;
    let last = total.div_ceil(page.per_page).max(1);
    match ctx.link_header(page.page, last) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

fn full_page_links(
    ctx: &Ctx<'_>,
    reply: Reply,
    page: Page,
    (more, total): (bool, usize),
    order: RelOrder,
) -> Result<Reply, ApiError> {
    let last = total.div_ceil(page.per_page).max(1);
    if page.page > last {
        return match ctx.link_header(page.page, last) {
            Some(link) => reply.header(LINK, &link),
            None => Ok(reply),
        };
    }
    let mut rels = Vec::with_capacity(3);
    let back = page.page > 1;
    if back && order == RelOrder::PrevFirst {
        rels.push((page.page - 1, "prev"));
    }
    if more {
        rels.push((page.page + 1, "next"));
    }
    if back {
        rels.push((1, "first"));
    }
    if back && order == RelOrder::FirstPrev {
        rels.push((page.page - 1, "prev"));
    }
    if rels.is_empty() {
        Ok(reply)
    } else {
        reply.header(LINK, &ctx.links(&rels))
    }
}

fn public(ctx: &Ctx<'_>, with_last: bool) -> Result<Reply, ApiError> {
    since_shape(ctx)?;
    let page = ctx.page_params_within(&PUBLIC)?;
    let since = since_of(ctx)?;
    let all = ctx.tx().table::<Gists>().iter().filter(|g| g.public);
    let (ids, shown) = newest_page(page, PUBLIC.results, since, all);
    let reply = render_ids(ctx, &ids)?;
    if with_last {
        let last = shown.div_ceil(page.per_page).max(1);
        return match ctx.link_header(page.page, last) {
            Some(link) => reply.header(LINK, &link),
            None => Ok(reply),
        };
    }
    let end = (page.page - 1).saturating_mul(page.per_page) + ids.len();
    let more = ids.len() == page.per_page && end < PUBLIC.results;
    full_page_links(ctx, reply, page, (more, shown), RelOrder::PrevFirst)
}

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Some(user) = caller(ctx).map(|u| u.id) else {
        return public(ctx, true);
    };
    let secret = reads_secret_of(ctx, user);
    let gists = ctx
        .tx()
        .table::<Gists>()
        .children(user)
        .filter(|g| secret || g.public);
    listing(ctx, gists)
}

pub(crate) fn list_public(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    public(ctx, false)
}

pub(crate) fn list_for_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    since_shape(ctx)?;
    let tx = ctx.tx();
    let login = ctx.param("username")?.trim_end_matches(' ');
    let user = tx
        .table::<Accounts>()
        .by_login(login)
        .map(|a| a.id)
        .or_else(|| Account::is_ghost(0, login).then(|| Account::ghost().id))
        .ok_or_else(|| ApiError::not_found().with_docs(USER_DOCS))?;
    let secret = reads_secret_of(ctx, user);
    let gists = tx
        .table::<Gists>()
        .children(user)
        .filter(|g| secret || g.public);
    listing(ctx, gists)
}

pub(crate) fn list_starred(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let user = crate::access::signed_in(ctx)?.id;
    let tx = ctx.tx();
    let gists_table = tx.table::<Gists>();
    let secret = reads_secret_of(ctx, user);
    let gists = tx
        .table::<GistStars>()
        .children(user)
        .filter_map(|s| gists_table.get(s.gist_id))
        .filter(|g| secret || g.public);
    listing(ctx, gists)
}

pub(crate) fn list_commits(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let gist = find(ctx)?;
    let view = View {
        tx,
        urls: ctx.urls(),
        base64: false,
        forks_and_history: false,
    };
    let page = ctx.page_params()?;
    let revisions = tx.table::<Revisions>();
    let rendered: Vec<_> = revisions
        .children(gist.id)
        .rev()
        .enumerate()
        .skip((page.page - 1).saturating_mul(page.per_page))
        .take(page.per_page)
        .map(|(rank, r)| view.commit(gist, r, rank))
        .collect();
    let more = rendered.len() == page.per_page;
    let total = if rendered.is_empty() {
        revisions.children(gist.id).count()
    } else {
        usize::MAX
    };
    let reply = Reply::json(&rendered)?.modified(gist.updated_at);
    full_page_links(ctx, reply, page, (more, total), RelOrder::FirstPrev)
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
