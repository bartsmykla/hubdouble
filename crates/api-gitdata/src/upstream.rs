use std::sync::Arc;

use hubdouble_git::GitError;
use hubdouble_model::{ApiError, Repo};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Repos};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::branch_rules::{Before, Guard, Via, refusal};
use crate::common::sender;
use crate::data::{Schema, checked, object_body, present};
use crate::refs::{denied_workflow, workflow_refusal};

const DOCS: &str = "https://docs.github.com/rest/branches/branches#sync-a-fork-branch-with-the-upstream-repository";

#[derive(Deserialize)]
struct SyncBody {
    #[serde(default, deserialize_with = "present")]
    branch: Option<Value>,
}

#[derive(Serialize)]
struct Merged {
    message: String,
    merge_type: &'static str,
    base_branch: String,
}

fn refused(message: impl Into<String>) -> ApiError {
    ApiError::unprocessable(message).with_docs(DOCS)
}

pub(crate) fn merge_upstream(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let body: SyncBody = object_body(ctx)?;
    let mut schema = Schema::default();
    let branch = schema.string(body.branch, "branch");
    schema.check()?;
    let branch = checked(branch)?;
    let repo: Arc<Repo> = Arc::clone(ctx.repo()?);
    let (git, tx) = (ctx.git(), ctx.tx());
    let upstream = repo
        .fork_of
        .and_then(|id| tx.table::<Repos>().get(id))
        .ok_or_else(|| refused("This repository is not a fork."))?;
    let owner = tx
        .table::<Accounts>()
        .get(upstream.owner_id)
        .ok_or_else(ApiError::not_found)?;
    let base_branch = format!("{}:{branch}", owner.login);
    let name = format!("refs/heads/{branch}");
    let tip = git
        .resolve_ref(tx, repo.id, &name)
        .map_err(|_| refused(format!("Branch {branch} not found.")))?;
    let theirs = git
        .resolve_ref(tx, upstream.id, &name)
        .map_err(|_| refused(format!("Upstream branch {base_branch} not found.")))?;
    let answer = |merge_type, message: String| {
        Reply::json(&Merged {
            message,
            merge_type,
            base_branch: base_branch.clone(),
        })
    };
    if git.is_ancestor(tx, repo.id, theirs, tip)? {
        return answer(
            "none",
            format!("This branch is not behind the upstream {base_branch}."),
        );
    }
    let fast_forward = git.is_ancestor(tx, repo.id, tip, theirs)?;
    let account = sender(ctx.actor())?.id;
    let (tx, git) = ctx.tx_mut_and_git()?;
    let made = if fast_forward {
        git.update_ref(tx, repo.id, account, &name, Some(tip), Some(theirs), false)?;
        theirs
    } else {
        let message = format!("Merge branch '{base_branch}' into {branch}");
        match git.merge(tx, repo.id, account, &name, &theirs.to_string(), &message) {
            Ok(merged) => merged.commit,
            Err(GitError::Conflict { .. }) => {
                return Err(ApiError::conflict("There are merge conflicts").with_docs(DOCS));
            }
            Err(e) => return Err(e.into()),
        }
    };
    let (tx, git, actor) = (ctx.tx(), ctx.git(), ctx.actor());
    if let Some(path) =
        denied_workflow(tx, git, actor, (&repo, &name, Before::Now), Some(tip), made)?
    {
        return Err(refused(workflow_refusal(actor, &path)));
    }
    let guard = Guard {
        tx,
        git,
        actor,
        repo: &repo,
        before: Before::Now,
    };
    let violations = guard
        .check(&name, (Some(tip), Some(made)), Via::Merge { head: theirs })
        .map_err(|e| e.with_docs(DOCS))?;
    if !violations.is_empty() {
        return Err(refusal(422, &violations, DOCS));
    }
    if fast_forward {
        answer(
            "fast-forward",
            format!("Successfully fetched and fast-forwarded from upstream {base_branch}."),
        )
    } else {
        answer(
            "merge",
            format!("Successfully fetched and merged from upstream {base_branch}."),
        )
    }
}
