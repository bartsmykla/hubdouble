use hubdouble_git::{ObjectId, Ref};
use hubdouble_model::{ApiError, Repo};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::Tx;
use serde::Serialize;

use crate::branch_rules::protected;
use crate::common::{Links, ObjectLink, commit_at};

const HEADS: &str = "refs/heads/";
const WHERE_HEAD_DOCS: &str =
    "https://docs.github.com/rest/commits/commits#list-branches-for-head-commit";
const RAILS_FALSE: [&str; 7] = ["0", "f", "F", "false", "FALSE", "off", "OFF"];

#[derive(Serialize)]
struct ShortBranch {
    name: String,
    commit: ObjectLink,
    protected: bool,
}

fn short_branch(tx: &Tx, links: &Links, repo: &Repo, r: &Ref) -> ShortBranch {
    let name = r.name.strip_prefix(HEADS).unwrap_or(&r.name).to_owned();
    ShortBranch {
        commit: ObjectLink {
            sha: r.target,
            url: format!("{}/commits/{}", links.api, r.target),
        },
        protected: protected(tx, repo, &name),
        name,
    }
}

pub(crate) fn list_branches(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let links = Links::of(ctx)?;
    let tx = ctx.tx();
    let wanted = ctx
        .query()
        .get("protected")
        .filter(|v| !v.is_empty())
        .map(|v| !RAILS_FALSE.contains(&v));
    let mut heads = ctx.git().refs(tx, repo.id, HEADS);
    if let Some(wanted) = wanted {
        heads.retain(|r| {
            protected(tx, repo, r.name.strip_prefix(HEADS).unwrap_or(&r.name)) == wanted
        });
    }
    ctx.page(&heads, |r| short_branch(tx, &links, repo, r))
}

pub(crate) fn branches_where_head(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let given = ctx.param("commit_sha")?;
    let (git, tx) = (ctx.git(), ctx.tx());
    if !git.has_refs(tx, repo.id) {
        return Err(ApiError::conflict("Git Repository is empty.").with_docs(WHERE_HEAD_DOCS));
    }
    let commit: ObjectId = commit_at(git, tx, repo.id, given)
        .map(|(id, _)| id)
        .or_else(|| git.abbreviated_commit(tx, repo.id, given))
        .ok_or_else(|| {
            ApiError::unprocessable(format!("No commit found for SHA: {given}"))
                .with_docs(WHERE_HEAD_DOCS)
        })?;
    let links = Links::of(ctx)?;
    let heads: Vec<ShortBranch> = git
        .refs(tx, repo.id, HEADS)
        .iter()
        .filter(|r| r.target == commit)
        .map(|r| short_branch(tx, &links, repo, r))
        .collect();
    Reply::json(&heads)
}
