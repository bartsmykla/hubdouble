mod html;
mod inline;
mod render;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

use hubdouble_auth::{Actor, Target, authorize};
use hubdouble_model::{AccountKind, ApiError, FieldError, Grant, Repo, Requirement, Scope};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Issues, Repos, Tx};
use serde_json::Value;

const HTML: &str = "text/html;charset=utf-8";
const DOCS: &str = "https://docs.github.com/v3/markdown/";
const RENDER_DOCS: &str =
    "https://docs.github.com/rest/markdown/markdown#render-a-markdown-document";
const RAW_DOCS: &str =
    "https://docs.github.com/rest/markdown/markdown#render-a-markdown-document-in-raw-mode";
const MAX_BODY_BYTES: usize = 401 * 1024;
const MAX_TEXT_CHARS: usize = 400 * 1024;
const MAX_MENTIONS: usize = 10_000;
const MAX_REFERENCES: usize = 500;
const RAW_TYPES: [&str; 2] = ["text/plain", "text/x-markdown"];

const READ_CONTENTS: Requirement = Requirement {
    any_of: &[Grant::read("contents")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const READ_ISSUES: Requirement = Requirement {
    any_of: &[Grant::read("issues")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const READ_PULLS: Requirement = Requirement {
    any_of: &[Grant::read("pull_requests"), Grant::read("issues")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

/// An account that a mention names.
pub(crate) struct Mentioned {
    pub(crate) login: String,
    pub(crate) organization: bool,
}

/// An issue or a pull request that a reference names.
pub(crate) struct Referenced {
    pub(crate) id: i64,
    pub(crate) pull: bool,
    pub(crate) owner: String,
    pub(crate) repo: String,
    pub(crate) number: i64,
    pub(crate) in_context: bool,
}

/// What a document may name on this server.
pub(crate) trait Lookup {
    fn account(&self, login: &str) -> Option<Mentioned>;
    /// The issue `number` of `owner/repo`, or of the context repository without a name, when
    /// the caller may read that repository.
    fn issue(&self, repo: Option<(&str, &str)>, number: i64) -> Option<Referenced>;
}

/// How a document is written.
pub(crate) struct Settings<'a> {
    /// GitHub's `gfm` mode, the form of a comment, where the default is the form of a file.
    pub(crate) gfm: bool,
    /// Whether the request names a repository that the caller may read as its context.
    pub(crate) context: bool,
    /// The form of a file on a repository page, which the HTML form of a file answers: the
    /// default mode with GitHub's page markup around headings and tables.
    pub(crate) page: bool,
    /// The web origin, without a trailing slash.
    pub(crate) web: &'a str,
    pub(crate) lookup: &'a dyn Lookup,
}

struct Stored<'a> {
    tx: &'a Tx,
    actor: &'a Actor,
    context: Option<Arc<Repo>>,
    mentions_left: Cell<usize>,
    references_left: Cell<usize>,
    read_repos: RefCell<HashMap<String, Option<Arc<Repo>>>>,
    read_grants: RefCell<HashMap<(i64, bool), bool>>,
}

impl Stored<'_> {
    /// The repository `owner/name` when the caller may read its contents, decided once for
    /// each name in a request.
    fn readable(&self, owner: &str, name: &str) -> Option<Arc<Repo>> {
        let key = format!("{owner}/{name}").to_lowercase();
        if let Some(known) = self.read_repos.borrow().get(&key) {
            return known.clone();
        }
        let found = self.checked(owner, name);
        self.read_repos.borrow_mut().insert(key, found.clone());
        found
    }

    fn checked(&self, owner: &str, name: &str) -> Option<Arc<Repo>> {
        let owner = self.tx.table::<Accounts>().by_login(owner)?;
        let repo = self.tx.table::<Repos>().by_name(owner.id, name)?;
        authorize(self.tx, self.actor, &READ_CONTENTS, Target::Repo(repo)).ok()?;
        Some(repo.clone())
    }

    /// Whether the caller holds the grant of an issue read, or of a pull request read, in
    /// `repo`, decided once for each in a request.
    fn may_read(&self, repo: &Arc<Repo>, pull: bool) -> bool {
        *self
            .read_grants
            .borrow_mut()
            .entry((repo.id, pull))
            .or_insert_with(|| {
                let needed = if pull { &READ_PULLS } else { &READ_ISSUES };
                authorize(self.tx, self.actor, needed, Target::Repo(repo)).is_ok()
            })
    }
}

impl Lookup for Stored<'_> {
    fn account(&self, login: &str) -> Option<Mentioned> {
        let left = self.mentions_left.get().checked_sub(1)?;
        let account = self.tx.table::<Accounts>().by_login(login)?;
        (account.kind != AccountKind::Bot).then(|| {
            self.mentions_left.set(left);
            Mentioned {
                login: account.login.clone(),
                organization: account.kind == AccountKind::Organization,
            }
        })
    }

    fn issue(&self, repo: Option<(&str, &str)>, number: i64) -> Option<Referenced> {
        let left = self.references_left.get().checked_sub(1)?;
        let repo = match repo {
            Some((owner, name)) => self.readable(owner, name)?,
            None => self.context.clone()?,
        };
        let issue = self.tx.table::<Issues>().by_number(repo.id, number)?;
        if !self.may_read(&repo, issue.pull.is_some()) {
            return None;
        }
        self.references_left.set(left);
        let owner = self.tx.table::<Accounts>().get(repo.owner_id)?;
        Some(Referenced {
            id: issue.id,
            pull: issue.pull.is_some(),
            owner: owner.login.clone(),
            repo: repo.name.clone(),
            number,
            in_context: self.context.as_ref().is_some_and(|c| c.id == repo.id),
        })
    }
}

struct Nothing;

impl Lookup for Nothing {
    fn account(&self, _: &str) -> Option<Mentioned> {
        None
    }

    fn issue(&self, _: Option<(&str, &str)>, _: i64) -> Option<Referenced> {
        None
    }
}

/// The HTML of a Markdown file of a repository, as GitHub writes one on a repository page.
pub(crate) fn file(text: &str, web: &str) -> String {
    render::render(
        text,
        &Settings {
            gfm: false,
            context: true,
            page: true,
            web: web.trim_end_matches('/'),
            lookup: &Nothing,
        },
    )
}

fn too_large() -> ApiError {
    ApiError::forbidden(concat!(
        "This API renders Markdown text up to 400 KB in size. ",
        "The requested text is too large to render via the API."
    ))
    .with_docs(DOCS)
    .with_error(FieldError {
        resource: "Markdown".to_owned(),
        field: "data".to_owned(),
        code: "too_large".to_owned(),
        message: None,
        value: None,
    })
}

fn answer(ctx: &Ctx<'_>, text: &str, gfm: bool, context: Option<&str>) -> Result<Reply, ApiError> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(too_large());
    }
    let mut stored = Stored {
        tx: ctx.tx(),
        actor: ctx.actor(),
        context: None,
        mentions_left: Cell::new(MAX_MENTIONS),
        references_left: Cell::new(MAX_REFERENCES),
        read_repos: RefCell::new(HashMap::new()),
        read_grants: RefCell::new(HashMap::new()),
    };
    stored.context = context
        .filter(|_| gfm)
        .and_then(|name| name.split_once('/'))
        .filter(|(_, name)| !name.contains('/'))
        .and_then(|(owner, name)| stored.readable(owner, name));
    let settings = Settings {
        gfm,
        context: stored.context.is_some(),
        page: false,
        web: ctx.urls().web.trim_end_matches('/'),
        lookup: &stored,
    };
    Ok(Reply::raw(HTML, render::render(text, &settings)))
}

pub(crate) fn render(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    if ctx.raw_body().len() > MAX_BODY_BYTES {
        return Err(too_large());
    }
    let not_an_object =
        || ApiError::bad_request("Body should be a JSON object").with_docs(RENDER_DOCS);
    if ctx.raw_body().iter().all(u8::is_ascii_whitespace) {
        return Err(not_an_object());
    }
    let Value::Object(body) = ctx.body::<Value>().map_err(|e| e.with_docs(RENDER_DOCS))? else {
        return Err(not_an_object());
    };
    let Some(Value::String(text)) = body.get("text") else {
        return Err(
            ApiError::unprocessable("Missing or invalid 'text' attribute in JSON request")
                .with_docs(RENDER_DOCS),
        );
    };
    let gfm = match body.get("mode") {
        None | Some(Value::Null) => false,
        Some(Value::String(mode)) if mode == "markdown" => false,
        Some(Value::String(mode)) if mode == "gfm" => true,
        Some(_) => return Err(ApiError::bad_request("Invalid rendering mode").with_docs(DOCS)),
    };
    answer(ctx, text, gfm, body.get("context").and_then(Value::as_str))
}

pub(crate) fn render_raw(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let sent = ctx.header("content-type").unwrap_or("");
    let media = sent.split(';').next().unwrap_or("").trim();
    if !RAW_TYPES.iter().any(|t| media.eq_ignore_ascii_case(t)) {
        return Err(
            ApiError::new(415, "Invalid request media type (expecting 'text/plain')")
                .with_docs(RAW_DOCS),
        );
    }
    if ctx.raw_body().len() > MAX_BODY_BYTES {
        return Err(too_large());
    }
    let text = String::from_utf8_lossy(ctx.raw_body());
    answer(ctx, &text, false, None)
}
