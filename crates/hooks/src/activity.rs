use hubdouble_model::{AccountKind, Event, Timestamp};
use hubdouble_store::{Accounts, ActivityEvent, ActivityEvents, Counters, Repos, Sequence, TxMut};
use pulldown_cmark::{Event as Markdown, Options, Parser, html};
use serde_json::{Map, Value, json};

const EXPIRED_EVENTS_PER_WRITE: usize = 64;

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

const SHORT_DESCRIPTION_CHARS: usize = 200;
const SHORT_DESCRIPTION_KEPT_CHARS: usize = 197;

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

fn pick(p: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|k| p.get(*k).map(|v| ((*k).to_owned(), v.clone())))
        .collect()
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

fn without_author_association(subject: Option<&Value>) -> Value {
    let mut subject = subject.cloned().unwrap_or_default();
    if let Some(fields) = subject.as_object_mut() {
        fields.remove("author_association");
    }
    subject
}

fn only(subject: Option<&Value>, fields: &[&str]) -> Map<String, Value> {
    subject
        .and_then(Value::as_object)
        .map_or_else(Map::new, |s| pick(s, fields))
}

fn markdown_chars(event: &Markdown<'_>) -> usize {
    match event {
        Markdown::Text(text) | Markdown::Code(text) => text.chars().count(),
        Markdown::SoftBreak | Markdown::HardBreak => 1,
        _ => 0,
    }
}

fn short_description_html(body: &str) -> (String, bool) {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events: Vec<Markdown<'_>> = Parser::new_ext(body, options)
        .map(|e| match e {
            Markdown::SoftBreak => Markdown::HardBreak,
            e => e,
        })
        .collect();
    let truncated = events.iter().map(markdown_chars).sum::<usize>() > SHORT_DESCRIPTION_CHARS;
    let mut shown = Vec::with_capacity(events.len());
    let mut open = Vec::new();
    let mut left = SHORT_DESCRIPTION_KEPT_CHARS;
    for event in events {
        let chars = markdown_chars(&event);
        if truncated && chars > left {
            let cut = match &event {
                Markdown::Text(text) | Markdown::Code(text) => {
                    text.chars().take(left).collect::<String>()
                }
                _ => String::new(),
            };
            let end = format!("{cut}…").into();
            shown.push(match event {
                Markdown::Code(_) => Markdown::Code(end),
                _ => Markdown::Text(end),
            });
            shown.extend(open.drain(..).rev().map(Markdown::End));
            break;
        }
        left = left.saturating_sub(chars);
        match &event {
            Markdown::Start(tag) => open.push(tag.to_end()),
            Markdown::End(_) => {
                open.pop();
            }
            _ => {}
        }
        shown.push(event);
    }
    let mut out = String::new();
    html::push_html(&mut out, shown.into_iter());
    (
        out.trim_end_matches('\n').replace("<br />", "<br>"),
        truncated,
    )
}

fn release(webhook: Option<&Value>) -> Value {
    let mut release = webhook.cloned().unwrap_or_default();
    let body = release.get("body").and_then(Value::as_str);
    let (short, truncated) = short_description_html(body.unwrap_or_default());
    if let Some(fields) = release.as_object_mut() {
        fields.insert("short_description_html".to_owned(), Value::from(short));
        fields.insert(
            "is_short_description_html_truncated".to_owned(),
            Value::from(truncated),
        );
    }
    release
}

fn payload(
    kind: &str,
    e: &Event,
    (repo_id, push_id): (i64, i64),
    now: Timestamp,
) -> Map<String, Value> {
    let p = &e.payload;
    let action = e.action.unwrap_or_default();
    let pull = || minimal_pull(p.get("pull_request").unwrap_or(&Value::Null));
    match kind {
        "PushEvent" => Map::from_iter([
            ("repository_id".to_owned(), Value::from(repo_id)),
            ("push_id".to_owned(), Value::from(push_id)),
            ("ref".to_owned(), p.get("ref").cloned().unwrap_or_default()),
            (
                "head".to_owned(),
                p.get("after").cloned().unwrap_or_default(),
            ),
            (
                "before".to_owned(),
                p.get("before").cloned().unwrap_or_default(),
            ),
        ]),
        "CreateEvent" | "DeleteEvent" => {
            let mut out = pick(
                p,
                &[
                    "ref",
                    "ref_type",
                    "master_branch",
                    "description",
                    "pusher_type",
                ],
            );
            out.insert("full_ref".to_owned(), full_ref(p));
            out
        }
        "IssuesEvent" => with_lists_after(
            with_action(
                Map::from_iter([(
                    "issue".to_owned(),
                    without_author_association(p.get("issue")),
                )]),
                action,
            ),
            action,
            p.get("issue"),
        ),
        "IssueCommentEvent" => with_action(
            Map::from_iter([
                (
                    "issue".to_owned(),
                    without_author_association(p.get("issue")),
                ),
                (
                    "comment".to_owned(),
                    without_author_association(p.get("comment")),
                ),
            ]),
            action,
        ),
        "PullRequestEvent" => {
            let subject = p.get("pull_request");
            let merged = subject.and_then(|s| s.get("merged")) == Some(&Value::Bool(true));
            let shown = if action == "closed" && merged {
                "merged"
            } else {
                action
            };
            let mut out =
                with_lists_after(with_action(pick(p, &["number"]), shown), action, subject);
            out.insert("pull_request".to_owned(), pull());
            out
        }
        "PullRequestReviewEvent" => {
            let mut review = only(p.get("review"), &REVIEW_FIELDS);
            review.insert("updated_at".to_owned(), json!(now));
            Map::from_iter([
                (
                    "action".to_owned(),
                    Value::from(review_action(action).unwrap_or_default()),
                ),
                ("review".to_owned(), Value::Object(review)),
                ("pull_request".to_owned(), pull()),
            ])
        }
        "PullRequestReviewCommentEvent" => {
            let comment = only(p.get("comment"), &REVIEW_COMMENT_FIELDS);
            let mut out = with_action(
                Map::from_iter([("comment".to_owned(), Value::Object(comment))]),
                action,
            );
            out.insert("pull_request".to_owned(), pull());
            out
        }
        "ReleaseEvent" => with_action(
            Map::from_iter([("release".to_owned(), release(p.get("release")))]),
            action,
        ),
        "MemberEvent" => with_action(pick(p, &["member"]), action),
        _ => Map::new(),
    }
}

pub(crate) fn record(tx: &mut TxMut<'_>, e: &Event) {
    if tx.is_quiet() || e.app_id.is_some() || e.installation_id.is_some() {
        return;
    }
    let (Some(repo_id), Some(kind)) = (e.repo_id, kind(e)) else {
        return;
    };
    let Some(repo) = tx.table::<Repos>().get(repo_id).cloned() else {
        return;
    };
    let Some(owner) = tx.table::<Accounts>().get(repo.owner_id).cloned() else {
        return;
    };
    let id = tx.table_mut::<Counters>().next(Sequence::Event);
    let now = tx.now();
    let row = ActivityEvent {
        id,
        kind,
        actor_id: e.sender_id,
        repo_id,
        repo_name: format!("{}/{}", owner.login, repo.name),
        org_id: (owner.kind == AccountKind::Organization).then_some(owner.id),
        payload: Value::Object(payload(kind, e, (repo_id, id), now)),
        public: !repo.is_private(),
        created_at: now,
    };
    let oldest = row
        .created_at
        .plus_seconds(-ActivityEvent::RETENTION_SECONDS);
    let mut events = tx.table_mut::<ActivityEvents>();
    let expired: Vec<i64> = events
        .iter()
        .take(EXPIRED_EVENTS_PER_WRITE)
        .filter(|e| e.created_at < oldest)
        .map(|e| e.id)
        .collect();
    events.remove_all(expired);
    let _ = events.insert(row);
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
        let p = payload("PushEvent", &e, (7, 9), Timestamp::SEED);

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
        let p = payload("CreateEvent", &e, (7, 9), Timestamp::SEED);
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
        let p = payload("PullRequestEvent", &e, (1, 9), Timestamp::SEED);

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
            payload("PullRequestEvent", &e, (1, 9), Timestamp::SEED)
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
        let assigned = payload("IssuesEvent", &issue, (1, 9), Timestamp::SEED);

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
        let review = payload("PullRequestReviewEvent", &review, (1, 9), now);
        let review_comment = payload(
            "PullRequestReviewCommentEvent",
            &review_comment,
            (1, 9),
            now,
        );
        let issue_comment = payload("IssueCommentEvent", &issue_comment, (1, 9), now);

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

    #[test]
    fn a_release_gets_githubs_short_description_of_its_body() {
        // Given release bodies of every length GitHub treats differently
        let long_word = "a".repeat(250);
        let long_lines = format!("{}\n{}", "b".repeat(100), "c".repeat(150));
        let cases = [
            ("", ("", false)),
            (
                "Fixes **one** bug.",
                ("<p>Fixes <strong>one</strong> bug.</p>", false),
            ),
            ("one\ntwo", ("<p>one<br>\ntwo</p>", false)),
        ];

        // When each becomes a short description
        // Then a body of up to 200 visible characters renders whole, and a longer one keeps
        // its first 197 visible characters, a line break counting as one, then an ellipsis
        for (body, (html, truncated)) in cases {
            assert_eq!(
                short_description_html(body),
                (html.to_owned(), truncated),
                "{body}"
            );
        }
        assert_eq!(
            short_description_html(&long_word),
            (format!("<p>{}…</p>", "a".repeat(197)), true)
        );
        assert_eq!(
            short_description_html(&long_lines),
            (
                format!("<p>{}<br>\n{}…</p>", "b".repeat(100), "c".repeat(96)),
                true
            )
        );
        let release = event(
            "release",
            Some("published"),
            json!({"release": {"id": 1, "body": "Fixes **one** bug."}}),
        );
        let p = payload("ReleaseEvent", &release, (1, 9), Timestamp::SEED);
        assert_eq!(
            p["release"],
            json!({"id": 1, "body": "Fixes **one** bug.",
                   "short_description_html": "<p>Fixes <strong>one</strong> bug.</p>",
                   "is_short_description_html_truncated": false})
        );
    }
}
