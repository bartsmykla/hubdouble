use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use hubdouble_auth::repo_role;
use hubdouble_model::{AccountKind, ApiError, Issue, Repo, Timestamp};
use hubdouble_store::{Accounts, ActivityEvent, ActivityEvents, Issues, Repos, Tx, TxMut};

use crate::tables::Subscriptions;
use crate::threads::{
    ASSIGN, AUTHOR, COMMENT, Cursor, Cursors, Following, Latest, MENTION, Notice, REVIEW_REQUESTED,
    STATE_CHANGE, SUBSCRIBED, Subject, Thread, Threads, subject_key,
};

const LOGIN_LENGTH: usize = 39;

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    let marks = line.get(indent..).filter(|_| indent <= 3)?;
    let mark = marks.bytes().next().filter(|b| matches!(b, b'`' | b'~'))?;
    let run = marks.bytes().take_while(|b| *b == mark).count();
    let rest = marks.get(run..)?;
    (run >= 3).then_some((mark, run, rest))
}

fn closes(rest: &[u8], run: usize) -> bool {
    rest.chunk_by(|a, b| (*a == b'`') == (*b == b'`'))
        .any(|chunk| chunk.first() == Some(&b'`') && chunk.len() == run)
}

fn inline<'t>(text: &'t str, found: &mut Vec<&'t str>) {
    let bytes = text.as_bytes();
    let mut span = 0;
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'`' {
            let run = bytes
                .get(at..)
                .unwrap_or_default()
                .iter()
                .take_while(|b| **b == b'`')
                .count();
            at += run;
            if span == run {
                span = 0;
            } else if span == 0 && closes(bytes.get(at..).unwrap_or_default(), run) {
                span = run;
            }
            continue;
        }
        at += 1;
        let after_word = at >= 2
            && bytes
                .get(at - 2)
                .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'@' | b'/'));
        if byte != b'@' || span != 0 || after_word {
            continue;
        }
        let length = bytes
            .get(at..)
            .unwrap_or_default()
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-')
            .count();
        let end = at + length;
        let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        let team = match bytes.get(end) {
            Some(b'/' | b'_') => true,
            Some(b'.') => bytes.get(end + 1).is_some_and(word),
            _ => false,
        };
        if let Some(login) = text.get(at..end).map(|l| l.trim_end_matches('-'))
            && !login.is_empty()
            && login.len() <= LOGIN_LENGTH
            && !team
        {
            found.push(login);
        }
        at = end;
    }
}

pub(crate) fn mentions(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut open: Option<(u8, usize)> = None;
    let mut prose = 0;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let Some((mark, run, rest)) = fence(line) else {
            continue;
        };
        match open {
            None if mark != b'`' || !rest.contains('`') => {
                inline(text.get(prose..start).unwrap_or_default(), &mut found);
                open = Some((mark, run));
            }
            Some((opened, least)) if opened == mark && run >= least && rest.trim().is_empty() => {
                open = None;
                prose = at;
            }
            _ => {}
        }
    }
    if open.is_none() {
        inline(text.get(prose..).unwrap_or_default(), &mut found);
    }
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    Own,
    Silent,
    Named,
    Standing,
}

struct Activity {
    issue: Arc<Issue>,
    title: String,
    only: Option<BTreeSet<i64>>,
    causes: Vec<(i64, &'static str, How)>,
    latest: Option<Latest>,
}

fn mentioned(
    tx: &Tx,
    text: Option<&str>,
    (actor_id, at): (i64, Timestamp),
    causes: &mut Vec<(i64, &'static str, How)>,
) {
    let accounts = tx.table::<Accounts>();
    for login in mentions(text.unwrap_or_default()) {
        if let Some(account) = accounts
            .by_login(login)
            .filter(|a| a.created_at <= at && a.id != actor_id)
        {
            causes.push((account.id, MENTION, How::Named));
        }
    }
}

fn read(tx: &Tx, event: &ActivityEvent) -> Option<Activity> {
    let payload = &event.payload;
    let action = payload["action"].as_str().unwrap_or_default();
    let subject = match event.kind {
        "IssuesEvent" | "IssueCommentEvent" => &payload["issue"],
        "PullRequestEvent" | "PullRequestReviewEvent" | "PullRequestReviewCommentEvent" => {
            &payload["pull_request"]
        }
        _ => return None,
    };
    let issue = tx
        .table::<Issues>()
        .by_number(event.repo_id, subject["number"].as_i64()?)?
        .clone();
    let by = (event.actor_id, event.created_at);
    let mut causes = Vec::new();
    let mut latest = None;
    let mut only = None;
    let mut own_how = How::Own;
    let mut assignees: Vec<i64> = issue.assignee_ids.clone();
    let own = match (event.kind, action) {
        ("IssuesEvent", "opened") => {
            mentioned(tx, subject["body"].as_str(), by, &mut causes);
            Some(AUTHOR)
        }
        ("PullRequestEvent", "opened") => {
            mentioned(tx, issue.body.as_deref(), by, &mut causes);
            Some(AUTHOR)
        }
        ("IssuesEvent" | "PullRequestEvent", "closed" | "merged" | "reopened") => {
            Some(STATE_CHANGE)
        }
        ("IssuesEvent" | "PullRequestEvent", "assigned") => {
            assignees = payload["assignees"]
                .as_array()
                .map(|listed| listed.iter().filter_map(|a| a["id"].as_i64()).collect())
                .unwrap_or(assignees);
            only = Some(assignees.iter().copied().collect());
            causes.extend(assignees.iter().map(|id| (*id, ASSIGN, How::Named)));
            None
        }
        ("IssueCommentEvent", "created") => {
            let comment = &payload["comment"];
            mentioned(tx, comment["body"].as_str(), by, &mut causes);
            latest = comment["id"].as_i64().map(Latest::IssueComment);
            Some(COMMENT)
        }
        ("PullRequestReviewEvent", "created") => {
            let body = payload["review"]["body"].as_str();
            mentioned(tx, body, by, &mut causes);
            if body.is_none_or(|text| text.trim().is_empty()) {
                own_how = How::Silent;
            }
            Some(COMMENT)
        }
        ("PullRequestReviewCommentEvent", "created") => {
            let comment = &payload["comment"];
            mentioned(tx, comment["body"].as_str(), by, &mut causes);
            latest = comment["id"].as_i64().map(Latest::ReviewComment);
            Some(COMMENT)
        }
        _ => return None,
    };
    let mut standing = vec![(issue.user_id, AUTHOR, How::Standing)];
    standing.extend(assignees.iter().map(|id| (*id, ASSIGN, How::Standing)));
    if let Some(pull) = &issue.pull {
        standing.extend(
            pull.requested_reviewers
                .iter()
                .map(|id| (*id, REVIEW_REQUESTED, How::Standing)),
        );
    }
    standing.append(&mut causes);
    standing.extend(own.map(|reason| (event.actor_id, reason, own_how)));
    let causes = standing;
    let title = subject["title"].as_str().unwrap_or(&issue.title).to_owned();
    Some(Activity {
        issue,
        title,
        only,
        causes,
        latest,
    })
}

fn sees(tx: &Tx, user_id: i64, repo: &Repo, event: &ActivityEvent) -> bool {
    tx.table::<Accounts>()
        .get(user_id)
        .is_some_and(|a| a.kind == AccountKind::User && a.created_at <= event.created_at)
        && ((event.public && !repo.is_private()) || repo_role(tx, user_id, repo).is_some())
}

fn followed(thread: &Thread, reason: &'static str, how: How, at: Timestamp) -> Option<Following> {
    let wakes = how != How::Silent && (reason == MENTION || reason == COMMENT);
    let own = matches!(how, How::Own | How::Silent);
    match thread.following {
        None if thread.muted && !wakes => None,
        None => Some(Following {
            reason,
            ignored: false,
            created_at: at,
        }),
        Some(_) if how == How::Standing => None,
        Some(held) if held.ignored && !wakes => None,
        Some(held) => Some(Following {
            reason: if own && reason != STATE_CHANGE {
                held.reason
            } else {
                reason
            },
            ignored: false,
            created_at: held.created_at,
        }),
    }
}

type Followers = HashMap<i64, HashMap<i64, BTreeSet<i64>>>;

fn followers<'f>(tx: &Tx, index: &'f mut Followers, issue: &Issue) -> &'f mut BTreeSet<i64> {
    index
        .entry(issue.repo_id)
        .or_insert_with(|| {
            let mut by_issue: HashMap<i64, BTreeSet<i64>> = HashMap::new();
            for thread in tx.table::<Threads>().in_repo(issue.repo_id) {
                if let Subject::Issue { issue_id, .. } = thread.subject {
                    by_issue.entry(issue_id).or_default().insert(thread.user_id);
                }
            }
            by_issue
        })
        .entry(issue.id)
        .or_default()
}

fn thread(tx: &mut TxMut<'_>, user_id: i64, issue: &Issue, title: &str) -> Thread {
    let subject = Subject::Issue {
        issue_id: issue.id,
        number: issue.number,
        pull: issue.pull.is_some(),
        title: title.to_owned(),
    };
    let held = tx
        .table::<Threads>()
        .by_key(&subject_key(user_id, issue.id))
        .cloned();
    if let Some(held) = held {
        return Thread::clone(&held);
    }
    Thread {
        id: tx.next_id(),
        user_id,
        repo_id: issue.repo_id,
        subject,
        following: None,
        muted: false,
        notice: None,
    }
}

fn take(tx: &mut TxMut<'_>, index: &mut Followers, event: &ActivityEvent) -> Result<(), ApiError> {
    let Some(activity) = read(tx, event) else {
        return Ok(());
    };
    let Some(repo) = tx.table::<Repos>().get(event.repo_id).cloned() else {
        return Ok(());
    };
    let issue = &activity.issue;
    let at = event.created_at;
    let known = followers(tx, index, issue);
    for (user_id, reason, how) in activity.causes.iter().copied() {
        if !sees(tx, user_id, &repo, event) {
            continue;
        }
        let mut thread = thread(tx, user_id, issue, &activity.title);
        let assigned = issue.assignee_ids.contains(&user_id);
        if let Some(following) = followed(&thread, reason, how, at) {
            thread.following = Some(Following {
                reason: if assigned && reason == MENTION {
                    ASSIGN
                } else {
                    following.reason
                },
                ..following
            });
            thread.muted = false;
            tx.table_mut::<Threads>().replace(thread)?;
            known.insert(user_id);
        }
    }
    let watching: HashMap<i64, bool> = tx
        .table::<Subscriptions>()
        .in_repo(repo.id)
        .map(|s| (s.user_id, s.ignored))
        .collect();
    let recipients: BTreeSet<i64> = known.iter().chain(watching.keys()).copied().collect();
    for user_id in recipients {
        let ignores_repo = watching.get(&user_id).copied();
        let left_out = activity
            .only
            .as_ref()
            .is_some_and(|only| !only.contains(&user_id));
        if user_id == event.actor_id
            || left_out
            || ignores_repo == Some(true)
            || !sees(tx, user_id, &repo, event)
        {
            continue;
        }
        let mut thread = thread(tx, user_id, issue, &activity.title);
        let reason = match thread.following {
            Some(following) if following.ignored => continue,
            Some(following) => following.reason,
            None if ignores_repo == Some(false) => SUBSCRIBED,
            None => continue,
        };
        let before = thread.notice;
        if let Subject::Issue { title, .. } = &mut thread.subject {
            title.clone_from(&activity.title);
        }
        thread.notice = Some(Notice {
            reason,
            updated_at: at,
            unread: true,
            last_read_at: before.and_then(|n| n.last_read_at),
            done: false,
            latest: activity.latest.or(before.and_then(|n| n.latest)),
        });
        tx.table_mut::<Threads>().replace(thread)?;
        known.insert(user_id);
    }
    Ok(())
}

pub(crate) fn sync(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    let from = tx.table::<Cursors>().get(0).map_or(i64::MIN, |c| c.next);
    let pending: Vec<Arc<ActivityEvent>> =
        tx.table::<ActivityEvents>().since(from).cloned().collect();
    let Some(newest) = pending.last() else {
        return Ok(());
    };
    let mut index = Followers::new();
    let oldest = tx.now().plus_seconds(-ActivityEvent::RETENTION_SECONDS);
    for event in pending.iter().filter(|e| e.created_at >= oldest) {
        take(tx, &mut index, event)?;
    }
    tx.table_mut::<Cursors>().replace(Cursor {
        next: newest.id + 1,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mention_is_a_login_after_an_at_sign_outside_code_and_not_a_team() {
        for (text, expected) in [
            ("@alice please look", vec!["alice"]),
            ("cc @alice, @bob-smith.", vec!["alice", "bob-smith"]),
            ("(@alice)", vec!["alice"]),
            ("mail alice@example.com", vec![]),
            ("ask @acme/reviewers", vec![]),
            (
                "run `@alice` or\n```\n@bob\n```\nthen @carol",
                vec!["carol"],
            ),
            ("``@alice`` and `` a ` @bob `` then @carol", vec!["carol"]),
            ("it's `WIP, @alice please look", vec!["alice"]),
            ("a `` b ` @alice and @bob", vec!["alice", "bob"]),
            ("~~~\n@alice\n~~~\n@bob", vec!["bob"]),
            (
                "@alice\n```rust\n@bob\n````\n@carol",
                vec!["alice", "carol"],
            ),
            ("```\n@alice\n~~~\n@bob\n```\n@carol", vec!["carol"]),
            ("```\n@alice", vec![]),
            ("```@alice``` and @bob", vec!["bob"]),
            ("@alice- and @", vec!["alice"]),
            ("ping @alice_bob and @carol.dave, then @erin.", vec!["erin"]),
            ("@@alice", vec![]),
            ("", vec![]),
        ] {
            assert_eq!(mentions(text), expected, "{text}");
        }
    }

    fn thread(following: Option<Following>, muted: bool) -> Thread {
        Thread {
            id: 1,
            user_id: 2,
            repo_id: 3,
            subject: Subject::Issue {
                issue_id: 4,
                number: 5,
                pull: false,
                title: String::new(),
            },
            following,
            muted,
            notice: None,
        }
    }

    #[test]
    fn an_ignored_or_left_thread_wakes_only_for_a_mention_or_an_own_comment() {
        // Given a thread that its user ignores, and one whose subscription the user deleted
        let held = Following {
            reason: AUTHOR,
            ignored: true,
            created_at: Timestamp::SEED,
        };
        let ignored = thread(Some(held), false);
        let left = thread(None, true);
        let later = Timestamp::SEED.plus_seconds(60);

        // Then an assignment, a state change and the standing causes leave both as they are
        for thread in [&ignored, &left] {
            assert_eq!(followed(thread, ASSIGN, How::Named, later), None);
            assert_eq!(followed(thread, STATE_CHANGE, How::Own, later), None);
            assert_eq!(followed(thread, AUTHOR, How::Standing, later), None);
        }

        // And a review without a body leaves both as they are, as it is no comment
        for thread in [&ignored, &left] {
            assert_eq!(followed(thread, COMMENT, How::Silent, later), None);
        }

        // And a mention or an own comment wakes them
        let woken = followed(&ignored, MENTION, How::Named, later);
        assert_eq!(
            woken,
            Some(Following {
                reason: MENTION,
                ignored: false,
                created_at: Timestamp::SEED
            })
        );
        let own = followed(&ignored, COMMENT, How::Own, later);
        assert_eq!(own.map(|f| (f.reason, f.ignored)), Some((AUTHOR, false)));
        let back = followed(&left, COMMENT, How::Own, later);
        assert_eq!(
            back.map(|f| (f.reason, f.created_at)),
            Some((COMMENT, later))
        );
    }

    #[test]
    fn an_own_state_change_sets_the_reason_and_an_own_comment_keeps_it() {
        // Given the thread of an author, as live GitHub showed `state_change` on the
        // subscription of a pull request that its author closed
        let held = Following {
            reason: AUTHOR,
            ignored: false,
            created_at: Timestamp::SEED,
        };
        let authored = thread(Some(held), false);
        let later = Timestamp::SEED.plus_seconds(60);

        // Then the author's own close gives state_change, and an own comment keeps author
        let closed = followed(&authored, STATE_CHANGE, How::Own, later);
        assert_eq!(closed.map(|f| f.reason), Some(STATE_CHANGE));
        let commented = followed(&authored, COMMENT, How::Own, later);
        assert_eq!(commented.map(|f| f.reason), Some(AUTHOR));
    }

    #[test]
    fn a_standing_cause_gives_a_subscription_only_where_none_is() {
        // Given a thread without a subscription and one with the reason comment
        let fresh = thread(None, false);
        let held = Following {
            reason: COMMENT,
            ignored: false,
            created_at: Timestamp::SEED,
        };
        let later = Timestamp::SEED.plus_seconds(60);

        // Then the author of the subject gets one on the first and keeps the second
        let made = followed(&fresh, AUTHOR, How::Standing, later);
        assert_eq!(
            made.map(|f| (f.reason, f.created_at)),
            Some((AUTHOR, later))
        );
        assert_eq!(
            followed(&thread(Some(held), false), AUTHOR, How::Standing, later),
            None
        );
    }
}
