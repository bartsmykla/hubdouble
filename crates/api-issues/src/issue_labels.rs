use std::sync::Arc;

use hubdouble_model::{ApiError, Issue, RepoRole};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Issues, Labels};
use serde_json::Value;

use crate::issues::{Change, issue_by_number, label_names};
use crate::shared::{full_name, invalid, label_view, labels_of, who};

const TRIAGE_ACCESS: &str = "Must have triage access to repository";

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let tx = ctx.tx();
    let issue = issue_by_number(tx, &repo, ctx.param_i64("issue_number")?)?;
    let labels = tx.table::<Labels>();
    let mut rows: Vec<_> = issue
        .label_ids
        .iter()
        .filter_map(|id| labels.get(*id))
        .collect();
    rows.sort_unstable_by_key(|l| l.id);
    let urls = ctx.urls();
    let full = full_name(tx, &repo);
    Ok(ctx
        .page(&rows, |l| label_view(urls, &full, l))?
        .modified(issue.updated_at))
}

fn names(ctx: &Ctx<'_>) -> Result<Vec<String>, ApiError> {
    if ctx.raw_body().is_empty() {
        return Ok(Vec::new());
    }
    match ctx.body::<Value>()? {
        Value::Null => Ok(Vec::new()),
        Value::String(name) => Ok(vec![name]),
        list @ Value::Array(_) => label_names(list),
        Value::Object(mut members) => match members.remove("labels") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::String(name)) => Ok(vec![name]),
            Some(list) => label_names(list),
        },
        _ => Err(invalid("Issue", "labels", "invalid")),
    }
}

enum Wanted<'n> {
    Exactly(&'n [String]),
    AllBut(&'n str),
}

fn replace(ctx: &mut Ctx<'_>, wanted: &Wanted<'_>) -> Result<Arc<Issue>, ApiError> {
    let repo = ctx.repo()?.clone();
    let number = ctx.param_i64("issue_number")?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Triage) {
        return Err(ApiError::forbidden(TRIAGE_ACCESS));
    }
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    let old = issue_by_number(tx, &repo, number)?;
    let kept: Vec<i64> = match wanted {
        Wanted::Exactly(names) => crate::labels::applied(tx, &repo, &who, names)?
            .iter()
            .map(|l| l.id)
            .collect(),
        Wanted::AllBut(name) => {
            let label = tx
                .table::<Labels>()
                .by_name(repo.id, name)
                .map(|l| l.id)
                .filter(|id| old.label_ids.contains(id))
                .ok_or_else(|| ApiError::new(404, "Label does not exist"))?;
            old.label_ids
                .iter()
                .copied()
                .filter(|id| *id != label)
                .collect()
        }
    };
    let added: Vec<i64> = kept
        .iter()
        .copied()
        .filter(|id| !old.label_ids.contains(id))
        .collect();
    let removed: Vec<i64> = old
        .label_ids
        .iter()
        .copied()
        .filter(|id| !kept.contains(id))
        .collect();
    if added.is_empty() && removed.is_empty() {
        return Ok(old);
    }
    let mut issue = Issue::clone(&old);
    issue.label_ids = kept;
    issue.updated_at = now;
    let issue = Arc::new(issue);
    tx.table_mut::<Issues>().replace(issue.clone())?;
    let mut change = Change::new(&repo, &who, git, now);
    change.labels(tx, &issue, &added, true)?;
    change.labels(tx, &issue, &removed, false)?;
    Ok(issue)
}

fn labels_reply(ctx: &Ctx<'_>, issue: &Issue) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    Reply::json(&labels_of(
        tx,
        ctx.urls(),
        &full_name(tx, repo),
        &issue.label_ids,
    ))
}

pub(crate) fn set(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let names = names(ctx)?;
    let issue = replace(ctx, &Wanted::Exactly(&names))?;
    labels_reply(ctx, &issue)
}

pub(crate) fn remove_all(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    replace(ctx, &Wanted::Exactly(&[]))?;
    Ok(Reply::empty())
}

pub(crate) fn remove(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let name = ctx.param("name")?.to_owned();
    let issue = replace(ctx, &Wanted::AllBut(&name))?;
    labels_reply(ctx, &issue)
}
