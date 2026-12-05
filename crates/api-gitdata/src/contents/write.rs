use std::sync::Arc;

use http::StatusCode;
use hubdouble_auth::Actor;
use hubdouble_git::{EntryMode, FileChange, ObjectData, ObjectId, ObjectKind, Signature};
use hubdouble_model::{ApiError, Repo, TokenKind};
use hubdouble_rest::{Ctx, Reply};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{At, Content, ContentTree};
use crate::branch_rules::{Before, Guard, Via, refusal};
use crate::common::{Links, commit_at, decode_base64, sender};
use crate::data::{GitCommit, NewPerson, Person, Schema, caller, checked, object_body, present};
use crate::refs::denied_workflow;

const PUT_DOCS: &str = "https://docs.github.com/rest/repos/contents#create-or-update-file-contents";
const DELETE_DOCS: &str = "https://docs.github.com/rest/repos/contents#delete-a-file";
const WORKFLOW_GRANTS: &str = "contents=write,workflows=write";

#[derive(Deserialize)]
struct FileBody {
    #[serde(default, deserialize_with = "present")]
    message: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    content: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    sha: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    branch: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    committer: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    author: Option<Value>,
}

#[derive(Serialize)]
struct FileCommit {
    content: Option<Content>,
    commit: GitCommit,
}

struct FileWrite {
    message: String,
    sha: Option<String>,
    branch: Option<String>,
    committer: Option<Person>,
    author: Option<Person>,
    docs: &'static str,
}

struct Parsed {
    write: FileWrite,
    content: Option<String>,
}

fn parse(ctx: &Ctx<'_>, put: bool) -> Result<Parsed, ApiError> {
    let body: FileBody = object_body(ctx)?;
    let mut schema = Schema::default();
    let message = schema.string(body.message, "message");
    let content = if put {
        schema.string(body.content, "content")
    } else {
        None
    };
    let sha = if put {
        schema.optional_string(body.sha, "sha")
    } else {
        schema.string(body.sha, "sha")
    };
    let branch = schema.optional_string(body.branch, "branch");
    let committer = schema
        .optional_object::<NewPerson>(body.committer, "committer")
        .map(|p| p.validate(&mut schema, true));
    let author = schema
        .optional_object::<NewPerson>(body.author, "author")
        .map(|p| p.validate(&mut schema, true));
    schema.check()?;
    Ok(Parsed {
        write: FileWrite {
            message: checked(message)?,
            sha,
            branch,
            committer,
            author,
            docs: if put { PUT_DOCS } else { DELETE_DOCS },
        },
        content,
    })
}

pub(crate) fn create_or_update_file(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Parsed { write, content } = parse(ctx, true)?;
    let content = checked(content)?;
    let data = decode_base64(&content).ok_or_else(|| {
        ApiError::unprocessable("content is not valid Base64").with_docs(PUT_DOCS)
    })?;
    write.apply(ctx, Some(&data))
}

pub(crate) fn delete_file(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Parsed { write, .. } = parse(ctx, false)?;
    write.apply(ctx, None)
}

fn workflow_denied(actor: &Actor) -> ApiError {
    match actor {
        Actor::User { token, .. }
            if token.kind == TokenKind::Personal || token.app_id.is_none() =>
        {
            ApiError::not_found()
        }
        _ => ApiError::forbidden("Resource not accessible by integration")
            .with_header("X-Accepted-GitHub-Permissions", WORKFLOW_GRANTS),
    }
}

impl FileWrite {
    fn signatures(&self, ctx: &Ctx<'_>) -> Result<(Signature, Signature, bool), ApiError> {
        let now = ctx.now();
        let committer = self
            .committer
            .as_ref()
            .map(|p| p.signature(now, "Commit", "committer", None))
            .transpose()?;
        let web_flow = matches!(ctx.actor(), Actor::Installation { .. })
            && self.author.is_none()
            && committer.is_none();
        let committer = match committer {
            Some(c) => c,
            None => caller(sender(ctx.actor())?, now),
        };
        let author = match &self.author {
            Some(p) => p.signature(now, "Commit", "author", None)?,
            None => committer.clone(),
        };
        Ok(if web_flow {
            (author, Signature::web_flow(now), true)
        } else {
            (author, committer, false)
        })
    }

    fn apply(&self, ctx: &mut Ctx<'_>, data: Option<&[u8]>) -> Result<Reply, ApiError> {
        let repo: Arc<Repo> = Arc::clone(ctx.repo()?);
        let path = ctx.param("path")?.trim_matches('/').to_owned();
        let branch = self
            .branch
            .clone()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| repo.default_branch.clone());
        let name = format!("refs/heads/{branch}");
        let (git, tx) = (ctx.git(), ctx.tx());
        let missing_branch =
            || ApiError::new(404, format!("Branch {branch} not found")).with_docs(self.docs);
        let parent = match git.resolve_ref(tx, repo.id, &name) {
            Ok(tip) => {
                Some(commit_at(git, tx, repo.id, &tip.to_string()).ok_or_else(missing_branch)?)
            }
            Err(_)
                if data.is_some()
                    && !git.has_refs(tx, repo.id)
                    && branch == repo.default_branch =>
            {
                None
            }
            Err(_) => return Err(missing_branch()),
        };
        let existing = parent.as_ref().and_then(|(_, commit)| {
            ContentTree {
                git,
                tx,
                repo: repo.id,
                root: commit.tree,
            }
            .entry(&path)
        });
        let change = match (&data, existing) {
            (_, Some((EntryMode::Tree | EntryMode::Submodule, _))) | (None, None) => {
                return Err(ApiError::not_found().with_docs(self.docs));
            }
            (Some(_), Some(_)) if self.sha.is_none() => {
                return Err(ApiError::unprocessable(
                    "Invalid request.\n\n\"sha\" wasn't supplied.",
                )
                .with_docs(self.docs));
            }
            (_, Some((_, blob))) if self.sha.as_deref() != Some(&blob.to_string()) => {
                return Err(ApiError::conflict(format!(
                    "{path} does not match {}",
                    self.sha.as_deref().unwrap_or_default()
                ))
                .with_docs(self.docs));
            }
            (Some(bytes), found) => FileChange::Write {
                path: path.clone(),
                data: Arc::from(*bytes),
                mode: found.map_or(EntryMode::File, |(mode, _)| mode),
            },
            (None, Some(_)) => FileChange::Delete { path: path.clone() },
        };
        let created = existing.is_none();
        let (author, committer, sign) = self.signatures(ctx)?;
        let account = sender(ctx.actor())?.id;
        let old = parent.as_ref().map(|(id, _)| *id);
        let (tx, git) = ctx.tx_mut_and_git()?;
        let made = git
            .commit(
                tx,
                repo.id,
                account,
                &name,
                old,
                std::slice::from_ref(&change),
                &self.message,
                &author,
                &committer,
                sign,
            )
            .map_err(|e| ApiError::from(e).with_docs(self.docs))?;
        self.check(ctx, &repo, &name, (old, made))?;
        answer(ctx, &repo, (&branch, &path), made, data.is_some()).map(|reply| {
            if created {
                reply.status(StatusCode::CREATED)
            } else {
                reply
            }
        })
    }

    fn check(
        &self,
        ctx: &Ctx<'_>,
        repo: &Arc<Repo>,
        name: &str,
        (old, made): (Option<ObjectId>, ObjectId),
    ) -> Result<(), ApiError> {
        let (tx, git, actor) = (ctx.tx(), ctx.git(), ctx.actor());
        if denied_workflow(tx, git, actor, (repo, name, Before::Now), old, made)?.is_some() {
            return Err(workflow_denied(actor).with_docs(self.docs));
        }
        let guard = Guard {
            tx,
            git,
            actor,
            repo,
            before: Before::Now,
        };
        let violations = guard
            .check(name, (old, Some(made)), Via::Push)
            .map_err(|e| e.with_docs(self.docs))?;
        if violations.is_empty() {
            Ok(())
        } else {
            Err(refusal(409, &violations, self.docs))
        }
    }
}

fn answer(
    ctx: &Ctx<'_>,
    repo: &Repo,
    (branch, path): (&str, &str),
    made: ObjectId,
    written: bool,
) -> Result<Reply, ApiError> {
    let (git, tx) = (ctx.git(), ctx.tx());
    let ObjectData::Commit(commit) = git.object(tx, repo.id, made)?.data else {
        return Err(ApiError::internal("a file write made no commit"));
    };
    let links = Links::of(ctx)?;
    let content = if written {
        let tree = ContentTree {
            git,
            tx,
            repo: repo.id,
            root: commit.tree,
        };
        let (_, blob) = tree
            .entry(path)
            .ok_or_else(|| ApiError::internal("a written file is not in its commit"))?;
        let size = git.blob_size(tx, repo.id, blob)?;
        let at = At {
            links: &links,
            urls: ctx.urls(),
            reference: branch,
            lists_submodule_type: false,
        };
        Some(at.content("file", path, blob, ObjectKind::Blob, size, None))
    } else {
        None
    };
    Reply::json(&FileCommit {
        content,
        commit: GitCommit::new(git, repo.id, &links, made, &commit),
    })
}
