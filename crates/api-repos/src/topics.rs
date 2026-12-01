use http::header::LINK;
use hubdouble_admin::Registrar;
use hubdouble_model::{ApiError, Grant, Requirement, Scope};
use hubdouble_rest::{Ctx, Reply};
use serde::Serialize;
use serde_json::Value;

use crate::METADATA;
use crate::edit::{self, Edit};

const REPLACE: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const MAX_TOPICS: usize = 20;
const MAX_TOPIC_LENGTH: usize = 50;
const REPLACE_DOCS: &str = "https://docs.github.com/rest/repos/repos#replace-all-repository-topics";

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.rest.handle("repos/get-all-topics", METADATA, list);
    r.rest.handle("repos/replace-all-topics", REPLACE, replace);
}

#[derive(Serialize)]
struct Topics<'a> {
    names: &'a [String],
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let topics = &ctx.repo()?.topics;
    let page = ctx.page_params()?;
    let start = (page.page - 1)
        .saturating_mul(page.per_page)
        .min(topics.len());
    let end = start.saturating_add(page.per_page).min(topics.len());
    let reply = Reply::json(&Topics {
        names: &topics[start..end],
    })?;
    let last = topics.len().div_ceil(page.per_page).max(1);
    match ctx.link_header(page.page, last) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

fn names(body: Value) -> Result<Vec<String>, ApiError> {
    let invalid = |reason: &str| {
        ApiError::unprocessable(format!("Invalid request.\n\n{reason}")).with_docs(REPLACE_DOCS)
    };
    let Value::Object(mut body) = body else {
        return Err(invalid("The request body must be an object."));
    };
    match body.remove("names") {
        None | Some(Value::Null) => Err(invalid("\"names\" wasn't supplied.")),
        Some(names) => serde_json::from_value(names)
            .map_err(|_| invalid("\"names\" must be an array of strings.")),
    }
}

fn valid(topic: &str) -> bool {
    topic.len() <= MAX_TOPIC_LENGTH
        && topic
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && topic
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn cleaned(names: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut topics: Vec<String> = Vec::with_capacity(names.len().min(MAX_TOPICS + 1));
    for name in names {
        let topic = name.to_lowercase();
        if !valid(&topic) {
            return Err(ApiError::unprocessable(
                "Topics must start with a lowercase letter or number, consist of 50 characters or less, and can include hyphens.",
            )
            .with_docs(REPLACE_DOCS));
        }
        if !topics.contains(&topic) {
            topics.push(topic);
        }
        if topics.len() > MAX_TOPICS {
            return Err(
                ApiError::unprocessable("A repository cannot have more than 20 topics.")
                    .with_docs(REPLACE_DOCS),
            );
        }
    }
    Ok(topics)
}

fn replace(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    crate::require_org_sso(ctx.tx(), ctx.actor(), &repo)?;
    let topics = cleaned(names(ctx.body()?)?)?;
    let sender = ctx.actor().account().map_or(repo.owner_id, |a| a.id);
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let edit = Edit {
        topics: Some(topics),
        ..Edit::default()
    };
    let new = edit::change(tx, git, now, &repo, edit, sender, false)?;
    Reply::json(&Topics { names: &new.topics })
}
