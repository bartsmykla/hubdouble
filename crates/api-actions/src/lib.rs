mod admin;
mod configuration;
mod lifecycle;
mod oidc;
mod runners;
mod runs;
mod secrets;
#[cfg(test)]
mod tests;
mod variables;
mod views;
mod workflows;

use http::header::LINK;
use hubdouble_admin::Registrar;
use hubdouble_git::{Git, ObjectId};
use hubdouble_model::{ApiError, FieldError, Grant, Repo, Requirement, Scope};
use hubdouble_rest::{Ctx, Page, Reply};
use hubdouble_store::{Deleted, Entity as _, TxMut, WorkflowJobs, WorkflowRuns};
use serde::Serialize;
use serde::ser::SerializeMap as _;

const ACTIONS_READ: Requirement = Requirement {
    scopes: &[],
    ..repository(&[Grant::read("actions")])
};
const ACTIONS_WRITE: Requirement = repository(&[Grant::write("actions")]);

const fn repository(any_of: &'static [Grant]) -> Requirement {
    Requirement {
        scope: Scope::Repo,
        any_of,
        all_of: &[],
        scopes: &["repo", "public_repo"],
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget_runs(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    let workflows: Vec<i64> = tx
        .table::<workflows::Workflows>()
        .in_repo(repo.id)
        .map(|w| w.id())
        .collect();
    let runs: Vec<i64> = tx
        .table::<WorkflowRuns>()
        .in_repo(repo.id)
        .map(|r| r.id)
        .collect();
    let jobs: Vec<i64> = tx
        .table::<WorkflowJobs>()
        .in_repo(repo.id)
        .map(|j| j.id)
        .collect();
    tx.table_mut::<runs::RunNumbers>().remove_all(workflows);
    tx.table_mut::<runs::RunContexts>().remove_all(runs);
    tx.table_mut::<runs::JobKeys>().remove_all(jobs);
    tx.table_mut::<runs::Attempts>().remove_in_repo(repo.id);
    tx.table_mut::<workflows::Workflows>()
        .remove_in_repo(repo.id);
    Ok(())
}

pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<workflows::Workflows>()
        .register_table::<runs::RunNumbers>()
        .register_table::<runs::RunContexts>()
        .register_table::<runs::Attempts>()
        .register_table::<runs::JobKeys>()
        .register_table::<configuration::Settings>()
        .register_table::<configuration::Entries>()
        .register_table::<oidc::SigningKey>()
        .on_delete(forget_runs)
        .on_delete(configuration::forget);
    r.git.on_ref_update(workflows::ref_updated);
    workflows::register(r.rest);
    runs::register(r.rest);
    runners::register(r);
    configuration::register(r);
    variables::register(r.rest);
    secrets::register(r.rest);
    oidc::register(r);
    admin::register(r.admin);
}

/// Refreshes the workflow index in the transaction that changes the default branch.
///
/// # Errors
///
/// Returns a store error if the index cannot be updated.
pub fn refresh_default_branch(
    tx: &mut TxMut<'_>,
    git: &Git,
    previous: &Repo,
    target: ObjectId,
) -> Result<(), ApiError> {
    let old = git
        .resolve_ref(
            tx,
            previous.id,
            &format!("refs/heads/{}", previous.default_branch),
        )
        .ok();
    workflows::refresh(tx, git, previous.id, old, Some(target))
}

fn invalid(resource: &str, field: &str, message: impl Into<String>) -> ApiError {
    ApiError::unprocessable(message).with_error(FieldError {
        resource: resource.to_owned(),
        field: field.to_owned(),
        code: "invalid".to_owned(),
        message: None,
        value: None,
    })
}

fn page<T: Serialize>(
    ctx: &Ctx<'_>,
    key: &str,
    count: usize,
    values: &[T],
) -> Result<Reply, ApiError> {
    page_sized(ctx, key, count, ctx.page_params()?, values)
}

fn page_sized<T: Serialize>(
    ctx: &Ctx<'_>,
    key: &str,
    count: usize,
    Page { page, per_page }: Page,
    values: &[T],
) -> Result<Reply, ApiError> {
    let body = Collection { key, count, values };
    let reply = Reply::json(&body)?;
    match ctx.link_header(page, count.div_ceil(per_page).max(1)) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

struct Collection<'a, T> {
    key: &'a str,
    count: usize,
    values: &'a [T],
}

impl<T: Serialize> Serialize for Collection<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("total_count", &self.count)?;
        map.serialize_entry(self.key, self.values)?;
        map.end()
    }
}

fn window(ctx: &Ctx<'_>) -> Result<(usize, usize), ApiError> {
    let Page { page, per_page } = ctx.page_params()?;
    Ok(((page - 1).saturating_mul(per_page), per_page))
}

fn page_of<T, R: Serialize>(
    ctx: &Ctx<'_>,
    key: &str,
    params: Page,
    items: &[T],
    render: impl Fn(&T) -> R,
) -> Result<Reply, ApiError> {
    let count = items.len();
    let start = (params.page - 1).saturating_mul(params.per_page).min(count);
    let end = start.saturating_add(params.per_page).min(count);
    let shown: Vec<R> = items[start..end].iter().map(render).collect();
    if count == 0 {
        return Reply::json(&Collection {
            key,
            count,
            values: &shown,
        });
    }
    page_sized(ctx, key, count, params, &shown)
}
