use std::sync::Arc;

use hubdouble_model::{ApiError, Issue, IssueState, Repo, RepoRole, Timestamp, node_id};
use hubdouble_render::{self as r, Urls};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Entity, Issues, Rows, Tx, TxMut};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::shared::{
    author, changed_from, created, emit, full_name, invalid, invalid_value, label_view,
    page_or_empty, payload_urls, to_value, who,
};

const NODE_PREFIX: &str = "MI";
const PUSH_ACCESS: &str = "Must have push access to repository";

/// A milestone of a repository. Its number comes from the repository's own milestone sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Milestone {
    pub id: i64,
    pub node_id: String,
    pub repo_id: i64,
    pub number: i64,
    pub title: String,
    pub description: Option<String>,
    pub creator_id: i64,
    pub open: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub due_on: Option<Timestamp>,
    pub closed_at: Option<Timestamp>,
}

impl Entity for Milestone {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn number(&self) -> Option<i64> {
        Some(self.number)
    }
}

pub type Milestones = Rows<Milestone>;

/// The milestone of an issue or pull request, keyed by the issue's ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueMilestone {
    pub issue_id: i64,
    pub repo_id: i64,
    pub milestone_id: i64,
}

impl Entity for IssueMilestone {
    fn id(&self) -> i64 {
        self.issue_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.milestone_id)
    }
}

pub type IssueMilestones = Rows<IssueMilestone>;

/// The last milestone number that a repository gave out, so a deleted number is not used again.
/// The row stays across a reset and when its repository is deleted, because a reset can bring
/// the repository back with its ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MilestoneNumber {
    pub repo_id: i64,
    pub last: i64,
}

impl Entity for MilestoneNumber {
    fn id(&self) -> i64 {
        self.repo_id
    }
    fn keep_on_reset(&self) -> bool {
        true
    }
}

pub type MilestoneNumbers = Rows<MilestoneNumber>;

#[derive(Serialize)]
pub(crate) struct View {
    url: String,
    html_url: String,
    labels_url: String,
    id: i64,
    node_id: String,
    number: i64,
    title: String,
    description: Option<String>,
    creator: r::SimpleUser,
    open_issues: usize,
    closed_issues: usize,
    state: &'static str,
    created_at: Timestamp,
    updated_at: Timestamp,
    due_on: Option<Timestamp>,
    closed_at: Option<Timestamp>,
}

fn state_name(open: bool) -> &'static str {
    if open { "open" } else { "closed" }
}

fn counts(tx: &Tx, milestone_id: i64) -> (usize, usize, Option<Timestamp>) {
    let issues = tx.table::<Issues>();
    let (mut open, mut closed, mut changed) = (0, 0, None);
    for row in tx.table::<IssueMilestones>().children(milestone_id) {
        let Some(issue) = issues.get(row.issue_id) else {
            continue;
        };
        match issue.state {
            IssueState::Open => open += 1,
            IssueState::Closed => closed += 1,
        }
        changed = changed.max(crate::events::last_state_change(tx, issue));
    }
    (open, closed, changed)
}

pub(crate) fn view(tx: &Tx, urls: &Urls, full: &str, m: &Milestone) -> View {
    let url = format!("{}/repos/{full}/milestones/{}", urls.api, m.number);
    let (open_issues, closed_issues, changed) = counts(tx, m.id);
    View {
        html_url: format!("{}/{full}/milestone/{}", urls.web, m.number),
        labels_url: format!("{url}/labels"),
        url,
        id: m.id,
        node_id: m.node_id.clone(),
        number: m.number,
        title: m.title.clone(),
        description: m.description.clone(),
        creator: author(tx, urls, m.creator_id),
        open_issues,
        closed_issues,
        state: state_name(m.open),
        created_at: m.created_at,
        updated_at: changed.map_or(m.updated_at, |at| at.max(m.updated_at)),
        due_on: m.due_on,
        closed_at: m.closed_at,
    }
}

pub(crate) fn of_issue(tx: &Tx, issue_id: i64) -> Option<&Arc<Milestone>> {
    let row = tx.try_table::<IssueMilestones>()?.get(issue_id)?;
    tx.try_table::<Milestones>()?.get(row.milestone_id)
}

pub(crate) fn changed(tx: &Tx, issue_id: i64) -> Option<Timestamp> {
    let milestone = of_issue(tx, issue_id)?;
    let (_, _, changed) = counts(tx, milestone.id);
    Some(changed.map_or(milestone.updated_at, |at| at.max(milestone.updated_at)))
}

pub(crate) fn value_of(tx: &Tx, urls: &Urls, full: &str, issue_id: i64) -> Option<Value> {
    let milestone = of_issue(tx, issue_id)?;
    serde_json::to_value(view(tx, urls, full, milestone)).ok()
}

pub(crate) fn by_number(tx: &Tx, repo: &Repo, number: i64) -> Option<Arc<Milestone>> {
    tx.table::<Milestones>().by_number(repo.id, number).cloned()
}

pub(crate) enum Wanted {
    None,
    Any,
    Exactly(i64),
}

impl Wanted {
    pub(crate) fn parse(tx: &Tx, repo: &Repo, value: &str) -> Option<Wanted> {
        match value {
            "none" => Some(Wanted::None),
            "*" => Some(Wanted::Any),
            number => {
                let milestone = by_number(tx, repo, leading_number(number)?)?;
                Some(Wanted::Exactly(milestone.id))
            }
        }
    }

    pub(crate) fn keeps(&self, rows: &IssueMilestones, issue_id: i64) -> bool {
        let of_issue = rows.get(issue_id).map(|row| row.milestone_id);
        match self {
            Wanted::None => of_issue.is_none(),
            Wanted::Any => of_issue.is_some(),
            Wanted::Exactly(id) => of_issue == Some(*id),
        }
    }
}

pub(crate) fn named(
    tx: &Tx,
    repo: &Repo,
    value: &Value,
) -> Result<Option<Arc<Milestone>>, ApiError> {
    let number = match value {
        Value::Null => return Ok(None),
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    };
    let text = || match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    number
        .and_then(|n| by_number(tx, repo, n))
        .map(Some)
        .ok_or_else(|| invalid_value("Issue", "milestone", &text()))
}

fn touch(tx: &mut TxMut<'_>, milestone_id: i64, now: Timestamp) -> Result<(), ApiError> {
    if let Some(old) = tx.table::<Milestones>().get(milestone_id).cloned() {
        let mut m = Milestone::clone(&old);
        m.updated_at = now;
        tx.table_mut::<Milestones>().replace(m)?;
    }
    Ok(())
}

pub(crate) fn assign(
    tx: &mut TxMut<'_>,
    issue: &Issue,
    to: Option<i64>,
    now: Timestamp,
) -> Result<(), ApiError> {
    if let Some(row) = tx.table_mut::<IssueMilestones>().remove(issue.id) {
        touch(tx, row.milestone_id, now)?;
    }
    if let Some(milestone_id) = to {
        tx.table_mut::<IssueMilestones>().insert(IssueMilestone {
            issue_id: issue.id,
            repo_id: issue.repo_id,
            milestone_id,
        })?;
        touch(tx, milestone_id, now)?;
    }
    Ok(())
}

pub(crate) fn payload(tx: &Tx, repo: &Repo, m: &Milestone) -> Result<Value, ApiError> {
    to_value(&view(tx, &payload_urls(tx), &full_name(tx, repo), m))
}

fn send(
    tx: &mut TxMut<'_>,
    repo: &Repo,
    m: &Milestone,
    action: &'static str,
    sender: i64,
    changes: Option<Map<String, Value>>,
) -> Result<(), ApiError> {
    let mut p = Map::new();
    p.insert("milestone".to_owned(), payload(tx, repo, m)?);
    if let Some(c) = changes {
        p.insert("changes".to_owned(), Value::Object(c));
    }
    emit(tx, "milestone", action, repo, sender, p);
    Ok(())
}

fn next_number(tx: &mut TxMut<'_>, repo_id: i64) -> Result<i64, ApiError> {
    let last = tx
        .table::<MilestoneNumbers>()
        .get(repo_id)
        .map_or(0, |n| n.last);
    let number = last + 1;
    tx.table_mut::<MilestoneNumbers>()
        .replace(MilestoneNumber {
            repo_id,
            last: number,
        })?;
    Ok(number)
}

enum Sent<T> {
    Absent,
    Null,
    Value(T),
}

struct Input {
    title: Option<String>,
    open: Option<bool>,
    description: Sent<String>,
    due_on: Sent<Timestamp>,
}

fn text(input: &Map<String, Value>, field: &str) -> Result<Sent<String>, ApiError> {
    match input.get(field) {
        None => Ok(Sent::Absent),
        Some(Value::Null) => Ok(Sent::Null),
        Some(Value::String(s)) => Ok(Sent::Value(s.clone())),
        Some(_) => Err(invalid("Milestone", field, "invalid")),
    }
}

impl Input {
    fn parse(input: &Map<String, Value>) -> Result<Input, ApiError> {
        let title = match text(input, "title")? {
            Sent::Absent | Sent::Null => None,
            Sent::Value(t) if t.trim().is_empty() => {
                return Err(invalid("Milestone", "title", "missing_field"));
            }
            Sent::Value(t) => Some(t),
        };
        let open = match text(input, "state")? {
            Sent::Absent | Sent::Null => None,
            Sent::Value(s) => match s.as_str() {
                "open" => Some(true),
                "closed" => Some(false),
                other => return Err(invalid_value("Milestone", "state", other)),
            },
        };
        let due_on = match text(input, "due_on")? {
            Sent::Absent => Sent::Absent,
            Sent::Null => Sent::Null,
            Sent::Value(s) => Sent::Value(
                Timestamp::parse(&s)
                    .ok()
                    .filter(|t| {
                        real_date(&s)
                            && (FIRST_SECOND_OF_0000..=LAST_SECOND_OF_9999).contains(&t.unix())
                    })
                    .ok_or_else(|| invalid_value("Milestone", "due_on", &s))?,
            ),
        };
        Ok(Input {
            title,
            open,
            description: text(input, "description")?,
            due_on,
        })
    }
}

fn title_taken(tx: &Tx, repo_id: i64, title: &str, except: Option<i64>) -> bool {
    tx.table::<Milestones>()
        .in_repo(repo_id)
        .any(|m| m.title == title && Some(m.id) != except)
}

const FIRST_SECOND_OF_0000: i64 = -62_167_219_200;
const LAST_SECOND_OF_9999: i64 = 253_402_300_799;

fn real_date(text: &str) -> bool {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<u32>().ok();
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=days).contains(&day) && real_offset(text)
}

fn real_offset(text: &str) -> bool {
    let Some(at) = text.get(19..).and_then(|rest| rest.find(['+', '-'])) else {
        return true;
    };
    let offset = &text[19 + at + 1..];
    let number = |range: std::ops::Range<usize>| offset.get(range)?.parse::<u32>().ok();
    matches!((number(0..2), number(3..5)), (Some(hours), Some(minutes)) if hours <= 23 && minutes <= 59)
}

fn leading_number(text: &str) -> Option<i64> {
    let text = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let bytes = digits.as_bytes();
    let mut kept = String::new();
    for (at, b) in bytes.iter().enumerate() {
        let joins = *b == b'_'
            && at > 0
            && bytes[at - 1].is_ascii_digit()
            && bytes.get(at + 1).is_some_and(u8::is_ascii_digit);
        if b.is_ascii_digit() {
            kept.push(char::from(*b));
        } else if !joins {
            break;
        }
    }
    kept.parse::<i64>().ok().map(|n| sign * n)
}

fn found(ctx: &Ctx<'_>, repo: &Repo) -> Result<Arc<Milestone>, ApiError> {
    leading_number(ctx.param("milestone_number")?)
        .and_then(|n| by_number(ctx.tx(), repo, n))
        .ok_or_else(ApiError::not_found)
}

type SortKey<'m> = (Option<i64>, &'m str);

pub(crate) fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let q = ctx.query();
    let open = match q.get("state") {
        Some("closed") => Some(false),
        Some("all") => None,
        _ => Some(true),
    };
    let sort = q.get("sort");
    let blank = sort.is_some_and(|s| s.trim().is_empty());
    let descending = blank || q.get("direction").is_some_and(|d| d != "asc");
    let tx = ctx.tx();
    let mut rows: Vec<(SortKey<'_>, &Arc<Milestone>)> = tx
        .table::<Milestones>()
        .in_repo(repo.id)
        .filter(|m| open.is_none_or(|o| m.open == o))
        .map(|m| {
            let key = match sort {
                None | Some("due_on") => (m.due_on.map(Timestamp::unix), ""),
                Some("completeness") => {
                    let (open, closed, _) = counts(tx, m.id);
                    (i64::try_from(completeness(open, closed)).ok(), "")
                }
                Some("number") => (None, ""),
                Some("title") => (None, m.title.as_str()),
                Some(_) => {
                    let (_, _, changed) = counts(tx, m.id);
                    let at = changed.map_or(m.updated_at, |at| at.max(m.updated_at));
                    (Some(at.unix()), "")
                }
            };
            (key, m)
        })
        .collect();
    rows.sort_by(|(a, m), (b, n)| a.cmp(b).then(m.number.cmp(&n.number)));
    if descending {
        rows.reverse();
    }
    let urls = ctx.urls();
    let full = full_name(tx, &repo);
    page_or_empty(ctx, &rows, |(_, m)| view(tx, urls, &full, m))
}

fn completeness(open: usize, closed: usize) -> u64 {
    let total = u64::try_from(open + closed).unwrap_or(u64::MAX);
    if total == 0 {
        return 0;
    }
    let closed = u64::try_from(closed).unwrap_or(u64::MAX);
    (closed.saturating_mul(20_000) + total) / total.saturating_mul(2)
}

pub(crate) fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let m = found(ctx, &repo)?;
    let tx = ctx.tx();
    let view = view(tx, ctx.urls(), &full_name(tx, &repo), &m);
    Ok(Reply::json(&view)?.modified(view.updated_at.max(repo.updated_at)))
}

pub(crate) fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let input = Input::parse(&ctx.body()?)?;
    let repo = ctx.repo()?.clone();
    let title = input
        .title
        .ok_or_else(|| invalid("Milestone", "title", "missing_field"))?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Write) {
        return Err(ApiError::forbidden(PUSH_ACCESS));
    }
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    if title_taken(tx, repo.id, &title, None) {
        return Err(invalid("Milestone", "title", "already_exists"));
    }
    let id = tx.next_id();
    let number = next_number(tx, repo.id)?;
    let mut m = tx.table_mut::<Milestones>().insert(Milestone {
        id,
        node_id: node_id::entity(NODE_PREFIX, id),
        repo_id: repo.id,
        number,
        title,
        description: match input.description {
            Sent::Value(d) => Some(d),
            Sent::Absent | Sent::Null => None,
        },
        creator_id: who.account.id,
        open: true,
        created_at: now,
        updated_at: now,
        due_on: match input.due_on {
            Sent::Value(t) => Some(t),
            Sent::Absent | Sent::Null => None,
        },
        closed_at: None,
    })?;
    send(tx, &repo, &m, "created", who.account.id, None)?;
    if input.open == Some(false) {
        let mut closed = Milestone::clone(&m);
        closed.open = false;
        closed.closed_at = Some(now);
        m = Arc::new(closed);
        tx.table_mut::<Milestones>().replace(m.clone())?;
        send(tx, &repo, &m, "closed", who.account.id, None)?;
    }
    let view = view(tx, &urls, &full_name(tx, &repo), &m);
    created(&view, &view.url)
}

pub(crate) fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let input = if ctx.raw_body().is_empty() {
        Input::parse(&Map::new())?
    } else {
        Input::parse(&ctx.body()?)?
    };
    let repo = ctx.repo()?.clone();
    let old = found(ctx, &repo)?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Write) {
        return Err(ApiError::forbidden(PUSH_ACCESS));
    }
    let urls = ctx.urls().clone();
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let mut m = Milestone::clone(&old);
    let mut changes = Map::new();
    if let Some(title) = input.title.filter(|t| *t != old.title) {
        if title_taken(tx, repo.id, &title, Some(old.id)) {
            return Err(invalid("Milestone", "title", "already_exists"));
        }
        changes.extend(changed_from("title", Value::from(old.title.clone())));
        m.title = title;
    }
    let description = match input.description {
        Sent::Absent => old.description.clone(),
        Sent::Null => None,
        Sent::Value(d) => Some(d),
    };
    if description != old.description {
        changes.extend(changed_from(
            "description",
            Value::from(old.description.clone().unwrap_or_default()),
        ));
        m.description = description;
    }
    let due_on = match input.due_on {
        Sent::Absent => old.due_on,
        Sent::Null => None,
        Sent::Value(t) => Some(t),
    };
    if due_on != old.due_on {
        let from = match old.due_on {
            Some(due) => to_value(&due)?,
            None => Value::from(""),
        };
        changes.extend(changed_from("due_on", from));
        m.due_on = due_on;
    }
    let moved = input.open.filter(|o| *o != old.open);
    if let Some(open) = moved {
        m.open = open;
        m.closed_at = (!open).then_some(now);
    }
    if m == *old {
        return Reply::json(&view(tx, &urls, &full_name(tx, &repo), &old));
    }
    m.updated_at = now;
    let m = Arc::new(m);
    tx.table_mut::<Milestones>().replace(m.clone())?;
    let sender = who.account.id;
    if !changes.is_empty() {
        send(tx, &repo, &m, "edited", sender, Some(changes))?;
    }
    if let Some(open) = moved {
        let action = if open { "opened" } else { "closed" };
        send(tx, &repo, &m, action, sender, None)?;
    }
    Reply::json(&view(tx, &urls, &full_name(tx, &repo), &m))
}

pub(crate) fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let m = found(ctx, &repo)?;
    let who = who(ctx, &repo)?;
    if !who.can(RepoRole::Write) {
        return Err(ApiError::forbidden(PUSH_ACCESS));
    }
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    send(tx, &repo, &m, "deleted", who.account.id, None)?;
    let left: Vec<Arc<Issue>> = tx
        .table::<IssueMilestones>()
        .children(m.id)
        .filter_map(|row| tx.table::<Issues>().get(row.issue_id))
        .cloned()
        .collect();
    for old in left {
        let mut issue = Issue::clone(&old);
        issue.updated_at = now;
        tx.table_mut::<Issues>().replace(issue)?;
    }
    tx.table_mut::<IssueMilestones>().remove_children(m.id);
    tx.table_mut::<Milestones>().remove(m.id);
    Ok(Reply::empty())
}

pub(crate) fn labels(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?.clone();
    let m = found(ctx, &repo)?;
    let tx = ctx.tx();
    let issues = tx.table::<Issues>();
    let labels = tx.table::<hubdouble_store::Labels>();
    let mut ids: Vec<i64> = Vec::new();
    for row in tx.table::<IssueMilestones>().children(m.id) {
        let Some(issue) = issues.get(row.issue_id) else {
            continue;
        };
        let mut of_issue = issue.label_ids.clone();
        of_issue.sort_unstable();
        for id in of_issue {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let rows: Vec<_> = ids.iter().filter_map(|id| labels.get(*id)).collect();
    let urls = ctx.urls();
    let full = full_name(tx, &repo);
    page_or_empty(ctx, &rows, |l| label_view(urls, &full, l))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    tx.table_mut::<IssueMilestones>().remove_in_repo(repo.id);
    tx.table_mut::<Milestones>().remove_in_repo(repo.id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_due_date_names_a_day_of_its_month() {
        assert!(real_date("2027-01-31T00:00:00Z"));
        assert!(real_date("2028-02-29T00:00:00Z"));
        assert!(!real_date("2027-02-29T00:00:00Z"));
        assert!(!real_date("2027-02-31T00:00:00Z"));
        assert!(!real_date("2027-04-31T00:00:00Z"));
        assert!(!real_date("2100-02-29T00:00:00Z"));
        assert!(real_date("2028-01-01T00:00:00+05:30"));
        assert!(real_date("2028-01-01T00:00:00.5-23:59"));
        assert!(!real_date("2028-01-01T00:00:00+00:60"));
        assert!(!real_date("2028-01-01T00:00:00-24:00"));
    }

    #[test]
    fn a_milestone_number_is_read_as_ruby_reads_a_leading_integer() {
        assert_eq!(leading_number("155"), Some(155));
        assert_eq!(leading_number("155suffix"), Some(155));
        assert_eq!(leading_number(" 155"), Some(155));
        assert_eq!(leading_number("1_55"), Some(155));
        assert_eq!(leading_number("1__55"), Some(1));
        assert_eq!(leading_number("155_"), Some(155));
        assert_eq!(leading_number("_155"), None);
        assert_eq!(leading_number("\u{a0}155"), None);
        assert_eq!(leading_number("abc"), None);
        assert_eq!(leading_number(""), None);
    }

    #[test]
    fn completeness_is_the_closed_percentage_at_two_decimals_and_zero_without_issues() {
        assert_eq!(completeness(0, 0), 0);
        assert_eq!(completeness(1, 1), 5_000);
        assert!(completeness(48, 1103) < completeness(18, 706));
        assert_eq!(completeness(3, 997), completeness(4, 1309));
        assert_eq!(completeness(0, 5), 10_000);
    }
}
