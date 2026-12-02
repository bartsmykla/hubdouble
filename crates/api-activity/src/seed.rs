use hubdouble_admin::SeedCtx;
use hubdouble_model::{AccountKind, ApiError, Timestamp};
use hubdouble_store::{Accounts, Issues, Repos};
use serde::Deserialize;
use serde_json::Value;

use crate::inbox::sync;
use crate::notifications::real_day;
use crate::threads::{
    Following, Notice, SUBSCRIBED, Subject, Thread, Threads, reason, subject_key,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubjectSeed {
    #[serde(rename = "type")]
    kind: String,
    title: String,
    url: String,
    latest_comment_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationSeed {
    user: String,
    repository: String,
    number: Option<i64>,
    subject: Option<SubjectSeed>,
    reason: Option<String>,
    unread: Option<bool>,
    updated_at: Option<String>,
    last_read_at: Option<String>,
}

fn seed_time(text: Option<&str>, now: Timestamp) -> Result<Option<Timestamp>, ApiError> {
    text.map(|text| {
        Timestamp::parse(text)
            .ok()
            .filter(|at| real_day(text) && *at <= now)
            .ok_or_else(|| invalid("A time is no RFC 3339 time of a real day up to now"))
    })
    .transpose()
}

fn invalid(message: &str) -> ApiError {
    ApiError::unprocessable(message)
}

pub(crate) fn notification(ctx: &mut SeedCtx<'_>, body: Value) -> Result<(), ApiError> {
    let seed: NotificationSeed =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    let now = ctx.clock.now();
    let tx = &mut ctx.tx;
    sync(tx)?;
    let user_id = tx
        .table::<Accounts>()
        .by_login(&seed.user)
        .filter(|a| a.kind == AccountKind::User)
        .map(|a| a.id)
        .ok_or_else(|| invalid("No such user"))?;
    let repo_id = seed
        .repository
        .split_once('/')
        .and_then(|(owner, name)| {
            let owner = tx.table::<Accounts>().by_login(owner)?;
            tx.table::<Repos>().by_name(owner.id, name)
        })
        .map(|r| r.id)
        .ok_or_else(|| invalid("No such repository"))?;
    let reason = match &seed.reason {
        Some(name) => reason(name).ok_or_else(|| invalid("No such reason"))?,
        None => SUBSCRIBED,
    };
    let (subject, held) = match (seed.number, seed.subject) {
        (Some(number), None) => {
            let issue = tx
                .table::<Issues>()
                .by_number(repo_id, number)
                .ok_or_else(|| invalid("No such issue or pull request"))?;
            let held = tx
                .table::<Threads>()
                .by_key(&subject_key(user_id, issue.id))
                .cloned();
            let subject = Subject::Issue {
                issue_id: issue.id,
                number,
                pull: issue.pull.is_some(),
                title: issue.title.clone(),
            };
            (subject, held)
        }
        (None, Some(subject)) => (
            Subject::Other {
                kind: subject.kind,
                title: subject.title,
                latest_comment_url: subject
                    .latest_comment_url
                    .unwrap_or_else(|| subject.url.clone()),
                url: subject.url,
            },
            None,
        ),
        _ => return Err(invalid("Give either number or subject")),
    };
    let updated_at = seed_time(seed.updated_at.as_deref(), now)?.unwrap_or(now);
    let last_read_at = seed_time(seed.last_read_at.as_deref(), now)?;
    let unread = seed.unread.unwrap_or(true);
    let before = held.as_ref().and_then(|t| t.notice);
    let followed = held.as_ref().and_then(|t| t.following);
    let following = if reason == SUBSCRIBED {
        followed
    } else {
        Some(Following {
            reason,
            ignored: followed.is_some_and(|f| f.ignored),
            created_at: followed.map_or(updated_at, |f| f.created_at),
        })
    };
    let id = match &held {
        Some(thread) => thread.id,
        None => tx.next_id(),
    };
    tx.table_mut::<Threads>().replace(Thread {
        id,
        user_id,
        repo_id,
        subject,
        following,
        muted: following.is_none() && held.as_ref().is_some_and(|t| t.muted),
        notice: Some(Notice {
            reason,
            updated_at,
            unread,
            last_read_at,
            done: false,
            latest: before.and_then(|n| n.latest),
        }),
    })?;
    Ok(())
}
