use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::{Target, authorize};
use hubdouble_git::{ObjectId, Ref};
use hubdouble_model::{ApiError, Grant, Repo, Requirement, Scope};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Repos, Tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::branch_rules::protected;
use crate::common::{Links, ObjectLink, commit_at, sender};
use crate::data::{Schema, checked, object_body, present};
use crate::repos::branch_reply;

const HEADS: &str = "refs/heads/";
const RENAME_DOCS: &str = "https://docs.github.com/rest/branches/branches#rename-a-branch";
const ADMINISTRATION: Requirement = Requirement {
    any_of: &[Grant::write("administration")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};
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

#[derive(Deserialize)]
struct NewName {
    #[serde(default, deserialize_with = "present")]
    new_name: Option<Value>,
}

pub(crate) fn rename_branch(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let old = ctx.param("branch")?.to_owned();
    let body: NewName = object_body(ctx)?;
    let mut schema = Schema::default();
    let new = schema.string(body.new_name, "new_name");
    schema.check()?;
    let new = checked(new)?;
    let repo: Arc<Repo> = Arc::clone(ctx.repo()?);
    let (git, tx) = (ctx.git(), ctx.tx());
    let (old_ref, new_ref) = (format!("{HEADS}{old}"), format!("{HEADS}{new}"));
    let tip = git
        .resolve_ref(tx, repo.id, &old_ref)
        .map_err(|_| ApiError::new(404, "Branch not found").with_docs(RENAME_DOCS))?;
    let default = old == repo.default_branch;
    if default || protected(tx, &repo, &old) {
        authorize(tx, ctx.actor(), &ADMINISTRATION, Target::Repo(&repo))
            .map_err(|e| e.with_docs(RENAME_DOCS))?;
    }
    if git.resolve_ref(tx, repo.id, &new_ref).is_ok() {
        return Err(ApiError::unprocessable("Reference already exists").with_docs(RENAME_DOCS));
    }
    let account = sender(ctx.actor())?.id;
    let (tx, git) = ctx.tx_mut_and_git()?;
    if default {
        let mut renamed = Repo::clone(&repo);
        renamed.default_branch.clone_from(&new);
        tx.table_mut::<Repos>().replace(renamed)?;
    }
    let refused = |e| ApiError::from(e).with_docs(RENAME_DOCS);
    git.update_ref(tx, repo.id, account, &new_ref, None, Some(tip), false)
        .map_err(refused)?;
    git.update_ref(tx, repo.id, account, &old_ref, Some(tip), None, true)
        .map_err(refused)?;
    Ok(branch_reply(ctx, new)?.status(StatusCode::CREATED))
}
