use std::collections::BTreeMap;

use hubdouble_model::{AccountKind, Event, Timestamp};
use hubdouble_store::{
    Accounts, ActivityEvent, ActivityEvents, Counters, Entity, Repos, Rows, Sequence, TxMut,
};
use serde_json::{Map, Value, json};

const EXPIRED_EVENTS_PER_WRITE: usize = 64;
const SECONDS_BETWEEN_SWEEPS: i64 = 60;
const TIMELINE_EVENTS: usize = 300;
const LEAST_SLACK: usize = 32;

/// The number of [`ActivityEvents`] rows of one repository at which the next pass removes the
/// events that no feed lists any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityTrim {
    pub repo_id: i64,
    pub at: usize,
}

/// One [`ActivityTrim`] per repository, keyed by the repository ID. Without the table, a
/// repository past 332 events is trimmed at every event.
pub type ActivityTrims = Rows<ActivityTrim>;

impl Entity for ActivityTrim {
    fn id(&self) -> i64 {
        self.repo_id
    }
}

/// The expiry round through the [`ActivityEvents`] log. While a round runs, each event reads
/// the next 64 IDs, and the round ends once an event reads fewer. The next round starts at the
/// lowest ID with the first event a minute after the last round started, or after the clock
/// moved back, so an expired event behind newer events with lower IDs leaves the log too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySweep {
    /// The lowest ID that the running round has not read yet, `None` between rounds.
    pub next: Option<i64>,
    pub started: Timestamp,
}

/// The one [`ActivitySweep`]. Without the table, each event reads the whole log.
pub type ActivitySweeps = Rows<ActivitySweep>;

impl Entity for ActivitySweep {
    fn id(&self) -> i64 {
        0
    }
}

const ISSUE_ACTIONS: [&str; 7] = [
    "opened",
    "closed",
    "reopened",
    "assigned",
    "unassigned",
    "labeled",
    "unlabeled",
];

const PULL_ACTIONS: [&str; 7] = ISSUE_ACTIONS;

const REVIEW_FIELDS: [&str; 10] = [
    "id",
    "node_id",
    "user",
    "body",
    "commit_id",
    "submitted_at",
    "state",
    "html_url",
    "pull_request_url",
    "_links",
];

const REVIEW_COMMENT_FIELDS: [&str; 20] = [
    "url",
    "pull_request_review_id",
    "id",
    "node_id",
    "diff_hunk",
    "path",
    "position",
    "original_position",
    "commit_id",
    "original_commit_id",
    "in_reply_to_id",
    "user",
    "body",
    "created_at",
    "updated_at",
    "html_url",
    "pull_request_url",
    "_links",
    "reactions",
    "subject_type",
];

fn kind(e: &Event) -> Option<&'static str> {
    let action = e.action.unwrap_or_default();
    Some(match e.name {
        "push" if e.payload.get("deleted") != Some(&Value::Bool(true)) => "PushEvent",
        "create" => "CreateEvent",
        "delete" => "DeleteEvent",
        "issues" if ISSUE_ACTIONS.contains(&action) => "IssuesEvent",
        "issue_comment" if action == "created" => "IssueCommentEvent",
        "pull_request" if PULL_ACTIONS.contains(&action) => "PullRequestEvent",
        "pull_request_review" if review_action(action).is_some() => "PullRequestReviewEvent",
        "pull_request_review_comment" if action == "created" => "PullRequestReviewCommentEvent",
        "release" if action == "published" => "ReleaseEvent",
        "member" if action == "added" => "MemberEvent",
        "repository" if action == "publicized" => "PublicEvent",
        "watch" if action == "started" => "WatchEvent",
        _ => return None,
    })
}

fn review_action(webhook: &str) -> Option<&'static str> {
    match webhook {
        "submitted" => Some("created"),
        "edited" => Some("updated"),
        "dismissed" => Some("dismissed"),
        _ => None,
    }
}

fn keep(mut p: Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    p.retain(|k, _| keys.contains(&k.as_str()));
    p
}

fn full_ref(p: &Map<String, Value>) -> Value {
    let name = p.get("ref").and_then(Value::as_str).unwrap_or_default();
    let space = match p.get("ref_type").and_then(Value::as_str) {
        Some("tag") => "tags",
        _ => "heads",
    };
    Value::String(format!("refs/{space}/{name}"))
}

fn side(side: &Value) -> Value {
    let repo = match &side["repo"] {
        Value::Null => Value::Null,
        repo => json!({"id": repo["id"], "url": repo["url"], "name": repo["name"]}),
    };
    json!({"ref": side["ref"], "sha": side["sha"], "repo": repo})
}

fn minimal_pull(pull: &Value) -> Value {
    json!({
        "id": pull["id"],
        "number": pull["number"],
        "url": pull["url"],
        "head": side(&pull["head"]),
        "base": side(&pull["base"]),
    })
}

fn with_action(mut payload: Map<String, Value>, action: &str) -> Map<String, Value> {
    payload.insert("action".to_owned(), Value::from(action));
    payload
}

fn with_lists_after(
    mut payload: Map<String, Value>,
    action: &str,
    subject: Option<&Value>,
) -> Map<String, Value> {
    let (list, item) = match action {
        "labeled" | "unlabeled" => ("labels", "label"),
        "assigned" | "unassigned" => ("assignees", "assignee"),
        _ => return payload,
    };
    let items = subject
        .and_then(|s| s.get(list))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let newest = items
        .as_array()
        .and_then(|a| a.last())
        .cloned()
        .unwrap_or_default();
    payload.insert(item.to_owned(), newest);
    payload.insert(list.to_owned(), items);
    payload
}

const EVENT_ISSUE_DROPS: [&str; 3] = ["author_association", "closed_by", "status"];

fn without(subject: Option<Value>, fields: &[&str]) -> Value {
    let mut subject = subject.unwrap_or_default();
    if let Some(map) = subject.as_object_mut() {
        for field in fields {
            map.remove(*field);
        }
    }
    subject
}

fn only(subject: Option<Value>, fields: &[&str]) -> Map<String, Value> {
    match subject {
        Some(Value::Object(mut s)) => {
            s.retain(|k, _| fields.contains(&k.as_str()));
            s
        }
        _ => Map::new(),
    }
}

fn payload(
    kind: &str,
    e: Event,
    (repo_id, push_id): (i64, i64),
    now: Timestamp,
) -> Map<String, Value> {
    let mut p = e.payload;
    let action = e.action.unwrap_or_default();
    let pull = |p: &Map<String, Value>| minimal_pull(p.get("pull_request").unwrap_or(&Value::Null));
    match kind {
        "PushEvent" => Map::from_iter([
            ("repository_id".to_owned(), Value::from(repo_id)),
            ("push_id".to_owned(), Value::from(push_id)),
            ("ref".to_owned(), p.remove("ref").unwrap_or_default()),
            ("head".to_owned(), p.remove("after").unwrap_or_default()),
            ("before".to_owned(), p.remove("before").unwrap_or_default()),
        ]),
        "CreateEvent" | "DeleteEvent" => {
            let full = full_ref(&p);
            let mut out = keep(
                p,
                &[
                    "ref",
                    "ref_type",
                    "master_branch",
                    "description",
                    "pusher_type",
                ],
            );
            out.insert("full_ref".to_owned(), full);
            out
        }
        "IssuesEvent" => {
            let issue = without(p.remove("issue"), &EVENT_ISSUE_DROPS);
            let mut out = with_lists_after(with_action(Map::new(), action), action, Some(&issue));
            out.insert("issue".to_owned(), issue);
            out
        }
        "IssueCommentEvent" => {
            let issue = without(p.remove("issue"), &EVENT_ISSUE_DROPS);
            let comment = without(p.remove("comment"), &["author_association"]);
            with_action(
                Map::from_iter([("issue".to_owned(), issue), ("comment".to_owned(), comment)]),
                action,
            )
        }
        "PullRequestEvent" => {
            let subject = p.get("pull_request");
            let merged = subject.and_then(|s| s.get("merged")) == Some(&Value::Bool(true));
            let shown = if action == "closed" && merged {
                "merged"
            } else {
                action
            };
            let number = p.get("number").cloned();
            let mut out = with_lists_after(with_action(Map::new(), shown), action, subject);
            if let Some(number) = number {
                out.insert("number".to_owned(), number);
            }
            out.insert("pull_request".to_owned(), pull(&p));
            out
        }
        "PullRequestReviewEvent" => {
            let pull_request = pull(&p);
            let mut review = only(p.remove("review"), &REVIEW_FIELDS);
            review.insert("updated_at".to_owned(), json!(now));
            Map::from_iter([
                (
                    "action".to_owned(),
                    Value::from(review_action(action).unwrap_or_default()),
                ),
                ("review".to_owned(), Value::Object(review)),
                ("pull_request".to_owned(), pull_request),
            ])
        }
        "PullRequestReviewCommentEvent" => {
            let pull_request = pull(&p);
            let comment = only(p.remove("comment"), &REVIEW_COMMENT_FIELDS);
            let mut out = with_action(
                Map::from_iter([("comment".to_owned(), Value::Object(comment))]),
                action,
            );
            out.insert("pull_request".to_owned(), pull_request);
            out
        }
        "ReleaseEvent" => with_action(keep(p, &["release"]), action),
        "MemberEvent" => with_action(keep(p, &["member"]), action),
        "WatchEvent" => with_action(Map::new(), action),
        _ => Map::new(),
    }
}

pub(crate) fn record(tx: &mut TxMut<'_>, e: Event) {
    if tx.is_quiet() || e.app_id.is_some() || e.installation_id.is_some() {
        return;
    }
    let (Some(repo_id), Some(kind)) = (e.repo_id, kind(&e)) else {
        return;
    };
    let Some(repo) = tx.table::<Repos>().get(repo_id) else {
        return;
    };
    let Some(owner) = tx.table::<Accounts>().get(repo.owner_id) else {
        return;
    };
    let repo_name = [owner.login.as_str(), "/", repo.name.as_str()].concat();
    let org_id = (owner.kind == AccountKind::Organization).then_some(owner.id);
    let public = !repo.is_private();
    let id = tx.table_mut::<Counters>().next(Sequence::Event);
    let now = tx.now();
    let actor_id = e.sender_id;
    let newest_so_far = tx
        .table::<ActivityEvents>()
        .iter()
        .next_back()
        .map_or(now, |last| last.newest_so_far.max(now));
    let row = ActivityEvent {
        id,
        kind,
        actor_id,
        repo_id,
        repo_name,
        org_id,
        payload: Value::Object(payload(kind, e, (repo_id, id), now)),
        public,
        created_at: now,
        newest_so_far,
    };
    let oldest = row
        .created_at
        .plus_seconds(-ActivityEvent::RETENTION_SECONDS);
    let round = tx
        .try_table::<ActivitySweeps>()
        .map(|sweeps| sweep_round(sweeps.get(0).map(|s| &**s), now));
    let (from, limit) = match round {
        Some(round) => (round.map(|(from, _)| from), EXPIRED_EVENTS_PER_WRITE),
        None => (Some(i64::MIN), usize::MAX),
    };
    let mut events = tx.table_mut::<ActivityEvents>();
    let mut next = None;
    if let Some(from) = from {
        let (mut read, mut after) = (0, i64::MIN);
        let expired: Vec<i64> = events
            .since(from)
            .take(limit)
            .inspect(|e| (read, after) = (read + 1, e.id.saturating_add(1)))
            .filter(|e| e.created_at < oldest)
            .map(|e| e.id)
            .collect();
        events.remove_all(expired);
        next = (read == limit).then_some(after);
    }
    let _ = events.insert(row);
    if let Some(Some((_, started))) = round {
        let _ = tx
            .table_mut::<ActivitySweeps>()
            .replace(ActivitySweep { next, started });
    }
    let count = tx.table::<ActivityEvents>().count_in_repo(repo_id);
    if count < TIMELINE_EVENTS + LEAST_SLACK
        || tx
            .try_table::<ActivityTrims>()
            .and_then(|trims| trims.get(repo_id))
            .is_some_and(|t| count < t.at)
    {
        return;
    }
    let mut events = tx.table_mut::<ActivityEvents>();
    let unlisted = beyond_every_timeline(&events, repo_id, oldest);
    events.remove_all(unlisted);
    let kept = events.count_in_repo(repo_id);
    if tx.try_table::<ActivityTrims>().is_some() {
        let _ = tx.table_mut::<ActivityTrims>().replace(ActivityTrim {
            repo_id,
            at: kept + LEAST_SLACK.max(kept / 4),
        });
    }
}

fn sweep_round(last: Option<&ActivitySweep>, now: Timestamp) -> Option<(i64, Timestamp)> {
    match last {
        Some(ActivitySweep {
            next: Some(next),
            started,
        }) => Some((*next, *started)),
        Some(last)
            if now >= last.started && now < last.started.plus_seconds(SECONDS_BETWEEN_SWEEPS) =>
        {
            None
        }
        _ => Some((i64::MIN, now)),
    }
}

fn beyond_every_timeline(events: &ActivityEvents, repo_id: i64, oldest: Timestamp) -> Vec<i64> {
    let mut by_org: BTreeMap<(Option<i64>, bool), Newest> = BTreeMap::new();
    let mut by_actor: BTreeMap<(i64, bool), Newest> = BTreeMap::new();
    events
        .in_repo(repo_id)
        .rev()
        .filter_map(|e| {
            let in_org = by_org.entry((e.org_id, e.public)).or_default();
            let of_actor = by_actor.entry((e.actor_id, e.public)).or_default();
            let listed = e.created_at >= oldest
                && (in_org.lists(e.created_at) || of_actor.lists(e.created_at));
            in_org.push(e.created_at);
            of_actor.push(e.created_at);
            (!listed).then_some(e.id)
        })
        .collect()
}

#[derive(Default)]
struct Newest {
    top: Vec<Timestamp>,
}

impl Newest {
    fn lists(&self, created_at: Timestamp) -> bool {
        self.top.len() < TIMELINE_EVENTS || self.top.last().is_some_and(|&t| t < created_at)
    }

    fn push(&mut self, created_at: Timestamp) {
        let full = self.top.len() == TIMELINE_EVENTS;
        match self.top.last() {
            Some(&last) if last >= created_at => {
                if !full {
                    self.top.push(created_at);
                }
            }
            _ => {
                if full {
                    self.top.pop();
                }
                let at = self.top.partition_point(|&t| t >= created_at);
                self.top.insert(at, created_at);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &'static str, action: Option<&'static str>, payload: Value) -> Event {
        Event {
            name,
            action,
            repo_id: Some(1),
            org_id: None,
            sender_id: 2,
            app_id: None,
            installation_id: None,
            payload: match payload {
                Value::Object(map) => map,
                _ => Map::new(),
            },
        }
    }

    const DAY: i64 = 24 * 60 * 60;

    fn trimmed(days: &[i64], oldest: Timestamp) -> Result<Vec<i64>, hubdouble_model::ApiError> {
        let store = hubdouble_store::StoreBuilder::new().build();
        store.update_quiet(|tx| {
            let newest = days
                .iter()
                .max()
                .map_or(Timestamp(0), |&day| Timestamp(day * DAY));
            for (id, &day) in (1..).zip(days) {
                tx.table_mut::<ActivityEvents>().insert(ActivityEvent {
                    id,
                    kind: "IssuesEvent",
                    actor_id: 2,
                    repo_id: 1,
                    repo_name: "acme/public".into(),
                    org_id: Some(3),
                    payload: Value::Null,
                    public: true,
                    created_at: Timestamp(day * DAY),
                    newest_so_far: newest,
                })?;
            }
            Ok(())
        })?;
        store.view(|tx| {
            Ok(beyond_every_timeline(
                tx.table::<ActivityEvents>(),
                1,
                oldest,
            ))
        })
    }

    #[test]
    fn a_trim_after_the_clock_moved_back_keeps_the_300_newest_events_from_before() {
        // Given 400 events on days 400 to 799, and then, after the clock moved back, 300 events
        // on days 0 to 299
        let days: Vec<i64> = (400..800).chain(0..300).collect();

        // When the trim runs with no event expired
        let unlisted = trimmed(&days, Timestamp(i64::MIN)).unwrap_or_else(|e| panic!("{e}"));

        // Then only the 100 oldest events from before the move are past every timeline, as 300
        // newer ones outlive each of them
        assert_eq!(unlisted, (1..=100).rev().collect::<Vec<i64>>());
    }

    #[test]
    fn a_trim_drops_an_expired_event_that_newer_events_do_not_hide() {
        // Given an event on day 100, and then, after the clock moved back, events on days 10 and
        // 50
        let days = [100, 10, 50];

        // When the trim runs while day 15 is the oldest day that a feed lists
        let unlisted = trimmed(&days, Timestamp(15 * DAY)).unwrap_or_else(|e| panic!("{e}"));

        // Then it drops only the event of day 10
        assert_eq!(unlisted, vec![2]);
    }

    #[test]
    fn webhook_events_map_to_the_event_types_of_the_events_api() {
        let cases = [
            (
                event("push", None, json!({"deleted": false})),
                Some("PushEvent"),
            ),
            (event("push", None, json!({"deleted": true})), None),
            (event("create", None, json!({})), Some("CreateEvent")),
            (
                event("issues", Some("opened"), json!({})),
                Some("IssuesEvent"),
            ),
            (event("issues", Some("deleted"), json!({})), None),
            (event("issues", Some("edited"), json!({})), None),
            (
                event("issue_comment", Some("created"), json!({})),
                Some("IssueCommentEvent"),
            ),
            (event("issue_comment", Some("edited"), json!({})), None),
            (
                event("pull_request", Some("unassigned"), json!({})),
                Some("PullRequestEvent"),
            ),
            (event("pull_request", Some("edited"), json!({})), None),
            (event("pull_request", Some("synchronize"), json!({})), None),
            (
                event("pull_request", Some("review_requested"), json!({})),
                None,
            ),
            (event("pull_request", Some("locked"), json!({})), None),
            (
                event("pull_request_review", Some("submitted"), json!({})),
                Some("PullRequestReviewEvent"),
            ),
            (
                event("repository", Some("publicized"), json!({})),
                Some("PublicEvent"),
            ),
            (event("repository", Some("renamed"), json!({})), None),
            (
                event("watch", Some("started"), json!({})),
                Some("WatchEvent"),
            ),
            (event("star", Some("created"), json!({})), None),
            (event("check_run", Some("created"), json!({})), None),
        ];
        for (e, expected) in cases {
            assert_eq!(kind(&e), expected, "{} {:?}", e.name, e.action);
        }
    }

    #[test]
    fn a_push_payload_has_the_short_form_of_the_events_api() {
        // Given a push webhook payload
        let e = event(
            "push",
            None,
            json!({"ref": "refs/heads/main", "before": "a", "after": "b", "commits": []}),
        );

        // When it becomes an event payload
        let p = payload("PushEvent", e, (7, 9), Timestamp::SEED);

        // Then it carries the five fields of GitHub's PushEvent and nothing else
        assert_eq!(
            Value::Object(p),
            json!({"repository_id": 7, "push_id": 9, "ref": "refs/heads/main",
                   "head": "b", "before": "a"})
        );
    }

    #[test]
    fn a_tag_creation_gets_the_full_tag_ref() {
        let e = event(
            "create",
            None,
            json!({"ref": "v1", "ref_type": "tag", "master_branch": "main",
                   "description": null, "pusher_type": "user"}),
        );
        let p = payload("CreateEvent", e, (7, 9), Timestamp::SEED);
        assert_eq!(p["full_ref"], "refs/tags/v1");
        assert_eq!(p["ref"], "v1");
    }

    #[test]
    fn a_pull_request_payload_keeps_only_the_minimal_pull_request() {
        // Given a pull request webhook payload with a full pull request
        let side = |r: &str| {
            json!({"ref": r, "sha": "s", "label": "x",
                   "repo": {"id": 1, "url": "u", "full_name": "o/r", "name": "r"}})
        };
        let e = event(
            "pull_request",
            Some("opened"),
            json!({"number": 3, "pull_request": {"id": 5, "number": 3, "url": "p",
                   "title": "t", "head": side("feature"), "base": side("main")}}),
        );

        // When it becomes an event payload
        let p = payload("PullRequestEvent", e, (1, 9), Timestamp::SEED);

        // Then the pull request has the minimal form, with the repository's short name
        assert_eq!(
            Value::Object(p),
            json!({"action": "opened", "number": 3, "pull_request": {
                "id": 5, "number": 3, "url": "p",
                "head": {"ref": "feature", "sha": "s", "repo": {"id": 1, "url": "u", "name": "r"}},
                "base": {"ref": "main", "sha": "s", "repo": {"id": 1, "url": "u", "name": "r"}},
            }})
        );
    }

    #[test]
    fn a_merge_shows_as_merged_and_a_label_or_assignee_change_carries_the_list_after_it() {
        // Given pull request and issue webhooks; the webhook names the label or assignee that
        // changed, and the subject holds the lists after the change
        let pull = |merged: bool, labels: Value| {
            json!({"id": 5, "number": 3, "url": "p", "merged": merged,
                   "labels": labels, "assignees": [],
                   "head": {"ref": "f", "sha": "s", "repo": null},
                   "base": {"ref": "m", "sha": "s", "repo": null}})
        };
        let shown = |action: &'static str, merged: bool, labels: Value| {
            let e = event(
                "pull_request",
                Some(action),
                json!({"number": 3, "label": {"name": "removed"}, "assignee": {"login": "bob"},
                       "pull_request": pull(merged, labels)}),
            );
            payload("PullRequestEvent", e, (1, 9), Timestamp::SEED)
        };
        let issue = event(
            "issues",
            Some("assigned"),
            json!({"assignee": {"login": "bob"},
                   "issue": {"labels": [], "assignees": [{"login": "bob"}, {"login": "alice"}],
                             "author_association": "OWNER"}}),
        );

        // When they become event payloads
        let merged = shown("closed", true, json!([]));
        let closed = shown("closed", false, json!([]));
        let unlabeled = shown(
            "unlabeled",
            false,
            json!([{"name": "bug"}, {"name": "docs"}]),
        );
        let last_unlabeled = shown("unlabeled", false, json!([]));
        let unassigned = shown("unassigned", false, json!([]));
        let opened = shown("opened", false, json!([{"name": "bug"}]));
        let assigned = payload("IssuesEvent", issue, (1, 9), Timestamp::SEED);

        // Then a merge is `merged`, a label or assignee change carries the list after it, and
        // the single label or assignee is the last one of that list, as GitHub's feed shows
        assert_eq!(merged["action"], "merged");
        assert_eq!(closed["action"], "closed");
        assert_eq!(
            (&unlabeled["label"], &unlabeled["labels"]),
            (
                &json!({"name": "docs"}),
                &json!([{"name": "bug"}, {"name": "docs"}])
            )
        );
        assert_eq!(unlabeled.get("assignee"), None);
        assert_eq!(
            (&last_unlabeled["label"], &last_unlabeled["labels"]),
            (&Value::Null, &json!([]))
        );
        assert_eq!(
            (&unassigned["assignee"], &unassigned["assignees"]),
            (&Value::Null, &json!([]))
        );
        assert_eq!((opened.get("label"), opened.get("labels")), (None, None));
        assert_eq!(assigned["assignee"], json!({"login": "alice"}));
        assert_eq!(assigned.get("labels"), None);
        assert_eq!(assigned["issue"].get("author_association"), None);
    }

    #[test]
    fn reviews_and_comments_carry_only_the_fields_of_the_events_api() {
        // Given review, review comment and issue comment webhooks in their webhook form
        let review = event(
            "pull_request_review",
            Some("edited"),
            json!({"review": {"id": 1, "node_id": "r", "user": null, "body": "b",
                              "commit_id": "c", "submitted_at": "2026-01-01T00:00:00Z",
                              "state": "approved", "html_url": "h", "pull_request_url": "p",
                              "_links": {}, "author_association": "OWNER"},
                   "pull_request": {}}),
        );
        let review_comment = event(
            "pull_request_review_comment",
            Some("created"),
            json!({"comment": {"id": 2, "body": "b", "path": "a.txt", "position": 1,
                               "line": 1, "side": "RIGHT", "start_line": null,
                               "original_line": 1, "author_association": "OWNER",
                               "subject_type": "line"},
                   "pull_request": {}}),
        );
        let issue_comment = event(
            "issue_comment",
            Some("created"),
            json!({"comment": {"id": 3, "author_association": "OWNER"},
                   "issue": {"id": 4, "author_association": "OWNER"}}),
        );
        let now = Timestamp::SEED.plus_seconds(60);

        // When they become event payloads
        let review = payload("PullRequestReviewEvent", review, (1, 9), now);
        let review_comment = payload("PullRequestReviewCommentEvent", review_comment, (1, 9), now);
        let issue_comment = payload("IssueCommentEvent", issue_comment, (1, 9), now);

        // Then the review keeps its lowercase state and gains the time of this change, and no
        // payload has an author association or a review comment's line fields
        assert_eq!(review["action"], "updated");
        assert_eq!(review["review"]["state"], "approved");
        assert_eq!(review["review"]["updated_at"], json!(now));
        assert_eq!(review["review"].get("author_association"), None);
        assert_eq!(
            review_comment["comment"],
            json!({"id": 2, "body": "b", "path": "a.txt", "position": 1, "subject_type": "line"})
        );
        assert_eq!(issue_comment["comment"], json!({"id": 3}));
        assert_eq!(issue_comment["issue"], json!({"id": 4}));
    }
}
