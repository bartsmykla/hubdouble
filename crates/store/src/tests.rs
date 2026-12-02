use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use bytes::Bytes;
use hubdouble_model::{
    Account, AccountKind, ApiError, App, Collaborator, Delivery, DeliveryRequest, DeliveryResponse,
    Environment, Installation, Issue, IssueState, Membership, MembershipState, OrgRole, Repo,
    RepoRole, RepositorySelection, Team, TeamMember, TeamPrivacy, TeamRepo, TeamRole, Timestamp,
    Token, TokenKind, Visibility, node_id,
};

use crate::{
    Accounts, ActivityEvent, ActivityEvents, Apps, Blob, Blobs, Committed, Counters, Deleted,
    DeletionSubscriber, Deliveries, Environments, EventList, Installations, Issues, Memberships,
    OutboxEntry, OutboxUse, Repos, Sequence, Store, StoreBuilder, Table, Teams, Tokens, TxMut,
};

#[derive(Clone, Default, Debug, PartialEq)]
struct Notes(Vec<String>);

impl Table for Notes {}

fn account(id: i64, login: &str) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.to_owned(),
        kind: AccountKind::User,
        name: None,
        email: None,
        company: None,
        blog: None,
        location: None,
        bio: None,
        twitter_username: None,
        description: None,
        site_admin: false,
        verified_email: true,
        sso_enforced: false,
        app_id: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn repo(id: i64, owner_id: i64, name: &str) -> Repo {
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id,
        name: name.to_owned(),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Private,
        fork_of: None,
        default_branch: "main".to_owned(),
        archived: false,
        disabled: false,
        is_template: false,
        has_issues: true,
        has_projects: true,
        has_wiki: true,
        has_discussions: false,
        allow_merge_commit: true,
        allow_squash_merge: true,
        allow_rebase_merge: true,
        squash_merge_commit_title: hubdouble_model::SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: hubdouble_model::SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        pushed_at: None,
    }
}

fn delivery(id: i64) -> Delivery {
    Delivery {
        id,
        guid: format!("00000000-0000-4000-8000-{id:012}"),
        app_id: 1,
        hook_id: 1,
        installation_id: None,
        repo_id: None,
        event: "ping".to_owned(),
        action: None,
        url: "http://receiver/".to_owned(),
        delivered_at: Timestamp::SEED,
        redelivery: false,
        duration: 0.1,
        status: "OK".to_owned(),
        status_code: 200,
        request: DeliveryRequest {
            headers: BTreeMap::new(),
            payload: Bytes::from_static(b"null"),
        },
        response: DeliveryResponse {
            headers: BTreeMap::new(),
            payload: None,
        },
    }
}

fn entry(event: &'static str) -> OutboxEntry {
    OutboxEntry {
        app_id: 1,
        hook_id: None,
        installation_id: None,
        repo_id: None,
        event: event.into(),
        action: None,
        payload: Bytes::from_static(b"{}"),
        redelivery_of: None,
    }
}

fn store() -> Store {
    let mut b = StoreBuilder::new();
    b.register_table::<Notes>();
    b.build()
}

fn seed(s: &Store) {
    s.update_quiet(|tx| {
        let id = tx.next_id();
        tx.table_mut::<Accounts>().insert(account(id, "Octo"))?;
        let rid = tx.next_id();
        tx.table_mut::<Repos>().insert(repo(rid, id, "Hello"))?;
        tx.table_mut::<Notes>()
            .get_mut()
            .0
            .push("seeded".to_owned());
        Ok(())
    })
    .unwrap();
}

#[derive(Debug, PartialEq)]
struct Seen {
    logins: Vec<String>,
    repo_found: bool,
    notes: Notes,
    next_id: i64,
    issue_number: i64,
    blob: bool,
}

fn seen(s: &Store) -> Seen {
    s.view(|tx| {
        Ok(Seen {
            logins: tx
                .table::<Accounts>()
                .iter()
                .map(|a| a.login.clone())
                .collect(),
            repo_found: tx
                .table::<Accounts>()
                .by_login("octo")
                .is_some_and(|a| tx.table::<Repos>().by_name(a.id, "hello").is_some()),
            notes: tx.table::<Notes>().clone(),
            next_id: tx.table::<Counters>().current(Sequence::Id),
            issue_number: tx.table::<Counters>().number(2),
            blob: tx.table::<Blobs>().get("log").is_some(),
        })
    })
    .unwrap()
}

fn change_everything(tx: &mut TxMut<'_>) -> Result<(), ApiError> {
    let id = tx.next_id();
    tx.table_mut::<Accounts>().insert(account(id, "hubot"))?;
    tx.table_mut::<Accounts>()
        .replace(account(1, "octo-renamed"))?;
    tx.table_mut::<Repos>().remove(2);
    tx.table_mut::<Notes>()
        .get_mut()
        .0
        .push("changed".to_owned());
    tx.table_mut::<Counters>().next_number(2);
    tx.table_mut::<Blobs>().insert(
        "log".to_owned(),
        Blob {
            content_type: "text/plain".to_owned(),
            data: Bytes::from_static(b"x"),
            link_key: None,
            cdn: false,
        },
    );
    tx.push_outbox(entry("push"));
    Ok(())
}

#[test]
fn a_failed_update_rolls_back_every_table_and_keeps_no_outbox_entry() {
    // Given a seeded store
    let s = store();
    seed(&s);
    let before = seen(&s);

    // When an update changes every kind of table and then fails
    let result = s.update(|tx| {
        change_everything(tx)?;
        Err::<(), _>(ApiError::unprocessable("no"))
    });

    // Then the error comes back, nothing changed and the outbox is empty
    assert_eq!(result.unwrap_err().status, 422);
    assert_eq!(seen(&s), before);
    assert_eq!(s.take_outbox(), Vec::new());
}

#[test]
fn a_panicking_update_rolls_back_every_table_and_keeps_no_outbox_entry() {
    let s = store();
    seed(&s);
    let before = seen(&s);

    let result = catch_unwind(AssertUnwindSafe(|| {
        s.update(|tx| -> Result<(), ApiError> {
            change_everything(tx)?;
            panic!("handler bug")
        })
    }));

    assert!(result.is_err());
    assert_eq!(seen(&s), before);
    assert_eq!(s.take_outbox(), Vec::new());
    s.update(change_everything).unwrap();
    assert_eq!(seen(&s).logins, ["octo-renamed", "hubot"]);
}

#[test]
fn a_panic_while_a_batch_removal_reads_its_ids_keeps_every_row() {
    // Given a seeded repository
    let s = store();
    seed(&s);
    let before = seen(&s);

    // When a batch removal reads the repository's ID and then panics on the next ID
    let result = catch_unwind(AssertUnwindSafe(|| {
        s.update(|tx| -> Result<(), ApiError> {
            let ids = [2, 0]
                .into_iter()
                .inspect(|&id| assert_ne!(id, 0, "unknown id"));
            tx.table_mut::<Repos>().remove_all(ids);
            Ok(())
        })
    }));

    // Then the update rolls back and the repository is still there
    assert!(result.is_err());
    assert_eq!(seen(&s), before);
}

#[test]
fn rollback_work_runs_latest_first_for_a_rolled_back_write_and_never_otherwise() {
    // Given work registered in a failed update, a panicking one, a committed one and a view,
    // and then a failed update that registers none
    let s = store();
    let ran = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let note = |name: &'static str| {
        let ran = ran.clone();
        move || ran.lock().push(name)
    };
    let failed = s.update(|tx| {
        tx.on_rollback(note("failed first"));
        tx.on_rollback(note("failed second"));
        assert_eq!(ran.lock().len(), 0);
        Err::<(), _>(ApiError::unprocessable("no"))
    });
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        s.update(|tx| -> Result<(), ApiError> {
            tx.on_rollback(note("panicked"));
            panic!("handler bug")
        })
    }));
    s.update(|tx| {
        tx.on_rollback(note("committed"));
        Ok(())
    })
    .unwrap();
    s.view(|tx| {
        tx.on_rollback(note("viewed"));
        Ok(())
    })
    .unwrap();
    let later = s.update(|_| Err::<(), _>(ApiError::unprocessable("no")));

    // Then only the rolled-back updates' work ran, each once and latest first
    assert!(failed.is_err() && panicked.is_err() && later.is_err());
    assert_eq!(*ran.lock(), ["failed second", "failed first", "panicked"]);
}

#[test]
fn committed_outbox_entries_keep_commit_order_and_quiet_updates_deliver_nothing() {
    let s = store();
    s.update(|tx| {
        tx.push_outbox(entry("create"));
        tx.push_outbox(entry("push"));
        Ok(())
    })
    .unwrap();
    s.update_quiet(|tx| {
        tx.push_outbox(entry("ping"));
        Ok(())
    })
    .unwrap();
    s.update(|tx| {
        tx.push_outbox(entry("issues"));
        Ok(())
    })
    .unwrap();

    let taken = s.take_outbox();
    let events: Vec<_> = taken.iter().map(|c| &*c.entry.event).collect();
    assert_eq!(events, ["create", "push", "issues"]);
    assert!(taken.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(s.take_outbox(), Vec::new());
}

#[test]
fn an_entry_past_the_outbox_limits_commits_over_budget_until_space_is_released() {
    // Given an outbox bounded to two entries and five payload bytes
    let s = store();
    s.limit_outbox(OutboxUse {
        events: 2,
        bytes: 5,
        refused_per_app: usize::MAX,
        ..OutboxUse::default()
    });
    let sized = |n: usize| OutboxEntry {
        payload: Bytes::from(vec![b'1'; n]),
        ..entry("push")
    };
    let commit = |n: usize| {
        s.update(|tx| {
            tx.push_outbox(sized(n));
            Ok(())
        })
        .unwrap();
    };

    // When entries of 2, 4, 3, 1 and 1 bytes commit, the third after one release
    commit(2);
    commit(4);
    commit(3);
    s.release_outbox(2);
    commit(1);
    commit(1);
    let _ = s.update(|tx| -> Result<(), ApiError> {
        tx.push_outbox(sized(1));
        Err(ApiError::not_found())
    });

    // Then each entry fits only while both limits hold, and a rolled-back one holds nothing
    let over: Vec<_> = s.take_outbox().iter().map(|c| c.over_budget).collect();
    assert_eq!(over, [false, true, false, false, true]);
    assert_eq!(
        s.outbox_use(),
        OutboxUse {
            events: 2,
            bytes: 4,
            ..OutboxUse::default()
        }
    );
}

#[test]
fn over_budget_entries_keep_only_the_newest_payloads_within_the_refused_limit() {
    // Given an outbox with room for one byte and five bytes of refused payload
    let s = store();
    s.limit_outbox(OutboxUse {
        events: 10,
        bytes: 1,
        refused_bytes: 5,
        refused_per_app: usize::MAX,
    });
    let commit = |n: usize| {
        s.update(|tx| {
            tx.push_outbox(OutboxEntry {
                payload: Bytes::from(vec![b'1'; n]),
                ..entry("push")
            });
            Ok(())
        })
        .unwrap();
    };

    // When one entry fits and over-budget entries of 2, 2, 3 and 2 bytes follow
    for n in [1, 2, 2, 3, 2] {
        commit(n);
    }

    // Then the oldest over-budget entries lost their payloads and the rest stay within the limit
    assert_eq!(s.outbox_use().refused_bytes, 5);
    let kept: Vec<_> = s
        .take_outbox()
        .iter()
        .map(|c| (c.over_budget, c.entry.payload.len()))
        .collect();
    assert_eq!(
        kept,
        [(false, 1), (true, 0), (true, 0), (true, 3), (true, 2)]
    );
    assert_eq!(s.outbox_use().refused_bytes, 5);
}

#[test]
fn a_taken_over_budget_entry_holds_its_refused_share_until_it_is_released() {
    // Given an outbox with room for one byte and five bytes of refused payload
    let s = store();
    s.limit_outbox(OutboxUse {
        events: 10,
        bytes: 1,
        refused_bytes: 5,
        refused_per_app: usize::MAX,
    });
    let commit = |n: usize| {
        s.update(|tx| {
            tx.push_outbox(OutboxEntry {
                payload: Bytes::from(vec![b'1'; n]),
                ..entry("push")
            });
            Ok(())
        })
        .unwrap();
    };
    let kept = |taken: Vec<Committed>| -> Vec<usize> {
        taken
            .iter()
            .filter(|c| c.over_budget)
            .map(|c| c.entry.payload.len())
            .collect()
    };
    commit(1);
    commit(3);
    assert_eq!(kept(s.take_outbox()), [3]);

    // When another over-budget entry of 3 bytes commits while the taken one is not yet logged
    commit(3);

    // Then it loses its payload, since the taken one still holds 3 of the 5 bytes
    assert_eq!(kept(s.take_outbox()), [0]);
    assert_eq!(s.outbox_use().refused_bytes, 3);

    // When the taken one is released and another over-budget entry of 3 bytes commits
    s.release_refused(3);
    commit(3);

    // Then that entry keeps its payload
    assert_eq!(kept(s.take_outbox()), [3]);
}

#[test]
fn an_app_keeps_only_its_newest_over_budget_entries_within_the_refused_count() {
    // Given an outbox with no room, which keeps two over-budget entries per App
    let s = store();
    s.limit_outbox(OutboxUse {
        refused_bytes: usize::MAX,
        refused_per_app: 2,
        ..OutboxUse::default()
    });
    let commit = |app_id: i64, n: usize| {
        s.update(|tx| {
            tx.push_outbox(OutboxEntry {
                app_id,
                payload: Bytes::from(vec![b'1'; n]),
                ..entry("push")
            });
            Ok(())
        })
        .unwrap();
    };

    // When App 1 commits entries of 1, 2, 3 and 4 bytes around one of 5 bytes for App 2
    commit(1, 1);
    commit(1, 2);
    commit(2, 5);
    commit(1, 3);
    commit(1, 4);

    // Then App 1 keeps its two newest, App 2 keeps its one, in commit order, and only they hold bytes
    assert_eq!(s.outbox_use().refused_per_app, 2);
    assert_eq!(s.outbox_use().refused_bytes, 12);
    let kept: Vec<_> = s
        .take_outbox()
        .iter()
        .map(|c| (c.entry.app_id, c.entry.payload.len()))
        .collect();
    assert_eq!(kept, [(2, 5), (1, 3), (1, 4)]);
}

#[test]
fn each_repository_hook_keeps_its_own_newest_over_budget_entries_within_the_refused_count() {
    // Given an outbox with no room, which keeps two over-budget entries per delivery target
    let s = store();
    s.limit_outbox(OutboxUse {
        refused_bytes: usize::MAX,
        refused_per_app: 2,
        ..OutboxUse::default()
    });
    let commit = |hook_id: i64, n: usize| {
        s.update(|tx| {
            tx.push_outbox(OutboxEntry {
                app_id: 0,
                hook_id: Some(hook_id),
                payload: Bytes::from(vec![b'1'; n]),
                ..entry("push")
            });
            Ok(())
        })
        .unwrap();
    };

    // When hook 7 commits an entry of 5 bytes and then hook 8 commits entries of 1, 2 and 3 bytes
    commit(7, 5);
    commit(8, 1);
    commit(8, 2);
    commit(8, 3);

    // Then hook 7 keeps its entry and hook 8 keeps its two newest
    let kept: Vec<_> = s
        .take_outbox()
        .iter()
        .map(|c| (c.entry.hook_id, c.entry.payload.len()))
        .collect();
    assert_eq!(kept, [(Some(7), 5), (Some(8), 2), (Some(8), 3)]);
}

#[test]
fn restore_releases_what_the_dropped_outbox_entries_held() {
    // Given committed entries that hold a share of the outbox limits
    let s = store();
    s.limit_outbox(OutboxUse {
        events: 10,
        bytes: 100,
        ..OutboxUse::default()
    });
    let snapshot = s.snapshot();
    s.update(|tx| {
        tx.push_outbox(entry("push"));
        tx.push_outbox(entry("issues"));
        Ok(())
    })
    .unwrap();

    // When the store is restored before the publisher takes them
    s.restore(&snapshot);

    // Then nothing holds the limits
    assert_eq!(s.outbox_use(), OutboxUse::default());
}

#[test]
fn restore_brings_back_the_seed_but_keeps_counters_and_the_delivery_log() {
    // Given a seeded store, its snapshot, and later changes
    let s = store();
    seed(&s);
    let snapshot = s.snapshot();
    let ids_at_seed = seen(&s).next_id;
    s.update(|tx| {
        change_everything(tx)?;
        tx.table_mut::<Deliveries>().insert(delivery(7))?;
        Ok(())
    })
    .unwrap();
    let epoch = s.epoch();

    // When the store is restored
    s.restore(&snapshot);

    // Then seeded rows and tables come back, sequences keep counting up, the delivery log stays, pending outbox entries are gone and the epoch moved on
    let after = seen(&s);
    assert_eq!(after.logins, ["Octo"]);
    assert!(after.repo_found);
    assert_eq!(after.notes, Notes(vec!["seeded".to_owned()]));
    assert!(!after.blob);
    assert_eq!(after.next_id, ids_at_seed + 1);
    assert_eq!(after.issue_number, 1);
    assert!(
        s.view(|tx| Ok(tx.table::<Deliveries>().get(7).is_some()))
            .unwrap()
    );
    assert_eq!(s.take_outbox(), Vec::new());
    assert!(s.epoch() > epoch);
    assert_eq!(s.update(|tx| Ok(tx.next_id())).unwrap(), ids_at_seed + 2);
}

#[test]
fn an_index_key_held_by_another_row_is_refused() {
    let s = store();
    seed(&s);

    let taken = s.update(|tx| {
        let id = tx.next_id();
        tx.table_mut::<Accounts>().insert(account(id, "OCTO"))?;
        Ok(())
    });

    assert_eq!(taken.unwrap_err().status, 422);
    assert_eq!(seen(&s).logins, ["Octo"]);
}

fn public_event(id: i64, actor_id: i64, repo_id: i64, org_id: i64) -> ActivityEvent {
    ActivityEvent {
        id,
        kind: "PushEvent",
        actor_id,
        repo_id,
        repo_name: "octo/hello".to_owned(),
        org_id: Some(org_id),
        payload: serde_json::Value::Null,
        public: true,
        created_at: Timestamp::SEED,
        newest_so_far: Timestamp::SEED,
    }
}

#[test]
fn an_event_list_holds_only_the_events_of_its_own_id() {
    // Given two events whose actors, repositories and organizations differ only in high bits
    let far = 1_i64 << 61;
    let s = store();
    s.update(|tx| {
        let mut events = tx.table_mut::<ActivityEvents>();
        events.insert(public_event(1, 7, 8, 9))?;
        events.insert(public_event(2, 7 + far, 8 + far, 9 + far))?;
        Ok(())
    })
    .unwrap();

    // When each list of the first IDs is read
    s.view(|tx| {
        let events = tx.table::<ActivityEvents>();
        let ids = |list| events.events_in(list).map(|e| e.id).collect::<Vec<_>>();

        // Then it lists only the first event
        assert_eq!(ids(EventList::PublicActor(7)), [1]);
        assert_eq!(ids(EventList::PublicRepo(8)), [1]);
        assert_eq!(ids(EventList::PublicOrg(9)), [1]);
        assert_eq!(ids(EventList::Org(9)), [1]);
        assert_eq!(ids(EventList::PublicActor(7 + far)), [2]);
        Ok(())
    })
    .unwrap();
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn note_deletion(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let name = match deleted {
        Deleted::Repo(r) => format!("repo {}", r.id),
        Deleted::Team(t) => format!("team {}", t.id),
        Deleted::Account(a) => format!("account {}", a.id),
        Deleted::Environment(e) => format!("environment {}", e.id),
        Deleted::Installation(i) => format!("installation {}", i.id),
    };
    let still_there = match deleted {
        Deleted::Repo(r) => tx.table::<Repos>().get(r.id).is_some(),
        Deleted::Team(_) => true,
        Deleted::Account(a) => tx.table::<Accounts>().get(a.id).is_some(),
        Deleted::Environment(e) => tx.table::<Environments>().get(e.id).is_some(),
        Deleted::Installation(i) => tx.table::<Installations>().get(i.id).is_some(),
    };
    tx.table_mut::<Notes>()
        .get_mut()
        .0
        .push(format!("{name} {still_there}"));
    Ok(())
}

fn refuse_deletion(_: &mut TxMut<'_>, _: &Deleted) -> Result<(), ApiError> {
    Err(ApiError::unprocessable("kept"))
}

fn deleting(subscriber: DeletionSubscriber) -> Store {
    let mut b = StoreBuilder::new();
    b.register_table::<Notes>().on_delete(subscriber);
    let s = b.build();
    s.update(|tx| {
        tx.table_mut::<Accounts>().insert(account(1, "octo"))?;
        tx.table_mut::<Accounts>().insert(account(2, "other"))?;
        tx.table_mut::<Repos>().insert(repo(10, 1, "first"))?;
        tx.table_mut::<Repos>().insert(repo(11, 1, "second"))?;
        tx.table_mut::<Repos>().insert(repo(12, 2, "kept"))?;
        Ok(())
    })
    .unwrap();
    s
}

#[test]
fn deleting_an_account_deletes_its_repositories_first_and_subscribers_see_the_rows() {
    // Given an account with two repositories and another account with one
    let s = deleting(note_deletion);

    // When the first account is deleted
    s.update(|tx| {
        let octo = tx.table::<Accounts>().get(1).cloned().unwrap();
        tx.delete(&Deleted::Account(octo))
    })
    .unwrap();

    // Then each repository went as its own deletion before the account, the subscriber saw
    // each row before the store dropped it, and the other account's repository stays
    s.view(|tx| {
        assert_eq!(
            tx.table::<Notes>().0,
            ["repo 10 true", "repo 11 true", "account 1 true"]
        );
        assert!(tx.table::<Accounts>().get(1).is_none());
        let repos: Vec<i64> = tx.table::<Repos>().iter().map(|r| r.id).collect();
        assert_eq!(repos, [12]);
        Ok(())
    })
    .unwrap();
}

fn team(id: i64, org_id: i64, parent_id: Option<i64>) -> Team {
    Team {
        id,
        node_id: node_id::entity(node_id::TEAM, id),
        org_id,
        name: format!("team-{id}"),
        slug: format!("team-{id}"),
        description: None,
        privacy: TeamPrivacy::Closed,
        notifications_enabled: true,
        parent_id,
        members: Vec::new(),
        repos: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

#[test]
fn a_replaced_row_is_found_only_by_its_new_members_parent_and_slug() {
    // Given two root teams and a child team of the first with members 7 and 8
    let s = store();
    let member = |user_id| TeamMember {
        user_id,
        role: TeamRole::Member,
    };
    s.update(|tx| {
        let mut teams = tx.table_mut::<Teams>();
        teams.insert(team(1, 2, None))?;
        teams.insert(team(3, 2, None))?;
        teams.insert(Team {
            members: vec![member(7), member(8)],
            ..team(4, 2, Some(1))
        })?;
        Ok(())
    })
    .unwrap();
    let seen = |s: &Store| {
        s.view(|tx| {
            let teams = tx.table::<Teams>();
            Ok((
                [7, 8, 9].map(|user| teams.teams_of(user).map(|t| t.id).collect::<Vec<_>>()),
                [1, 3].map(|parent| teams.child_teams(parent).map(|t| t.id).collect::<Vec<_>>()),
                ["team-4", "renamed"].map(|slug| teams.by_slug(2, slug).map(|t| t.id)),
            ))
        })
        .unwrap()
    };

    // When the child team is replaced with other members and the same parent and slug
    s.update(|tx| {
        tx.table_mut::<Teams>().replace(Team {
            members: vec![member(8), member(9)],
            ..team(4, 2, Some(1))
        })?;
        Ok(())
    })
    .unwrap();

    // Then it is a team of its new members only
    assert_eq!(
        seen(&s),
        (
            [vec![], vec![4], vec![4]],
            [vec![4], vec![]],
            [Some(4), None]
        )
    );

    // When it is replaced again under the other parent with another slug
    s.update(|tx| {
        tx.table_mut::<Teams>().replace(Team {
            slug: "renamed".to_owned(),
            members: vec![member(9)],
            ..team(4, 2, Some(3))
        })?;
        Ok(())
    })
    .unwrap();

    // Then only its new parent, slug and member find it
    assert_eq!(
        seen(&s),
        (
            [vec![], vec![], vec![4]],
            [vec![], vec![4]],
            [None, Some(4)]
        )
    );
}

#[test]
fn deleting_an_account_deletes_deep_chains_of_private_forks_and_nested_teams_deepest_first() {
    // Given a chain of private forks under the account's first repository, and a chain of
    // nested teams under its root team, each deeper than a call per level fits in a stack
    const DEPTH: i64 = 1_000;
    let s = deleting(note_deletion);
    s.update(|tx| {
        for level in 1..=DEPTH {
            let mut fork = repo(1_000 + level, 2, &format!("fork-{level}"));
            fork.fork_of = Some(if level == 1 { 10 } else { 999 + level });
            tx.table_mut::<Repos>().insert(fork)?;
        }
        tx.table_mut::<Teams>().insert(team(100_000, 1, None))?;
        for level in 1..=DEPTH {
            tx.table_mut::<Teams>()
                .insert(team(100_000 + level, 1, Some(99_999 + level)))?;
        }
        Ok(())
    })
    .unwrap();

    // When the account is deleted
    s.update(|tx| {
        let octo = tx.table::<Accounts>().get(1).cloned().unwrap();
        tx.delete(&Deleted::Account(octo))
    })
    .unwrap();

    // Then each fork and each nested team went before its parent, and only the other
    // account's own repository stays
    let forks = (1_001..=1_000 + DEPTH)
        .rev()
        .map(|id| format!("repo {id} true"));
    let teams = (100_001..=100_000 + DEPTH)
        .rev()
        .map(|id| format!("team {id} true"));
    let expected: Vec<String> = forks
        .chain(["repo 10 true".to_owned(), "repo 11 true".to_owned()])
        .chain(teams)
        .chain(["team 100000 true".to_owned(), "account 1 true".to_owned()])
        .collect();
    s.view(|tx| {
        assert_eq!(tx.table::<Notes>().0, expected);
        let repos: Vec<i64> = tx.table::<Repos>().iter().map(|r| r.id).collect();
        assert_eq!(repos, [12]);
        assert_eq!(tx.table::<Teams>().iter().count(), 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn deleting_an_account_whose_forks_teams_and_app_bots_form_cycles_deletes_each_once() {
    // Given two private repositories that are forks of each other, two teams that are parents
    // of each other, and an app of the account whose bot owns an app whose bot is the account
    let s = deleting(note_deletion);
    s.update(|tx| {
        let mut x = repo(20, 1, "x");
        x.fork_of = Some(21);
        let mut y = repo(21, 1, "y");
        y.fork_of = Some(20);
        tx.table_mut::<Repos>().insert(x)?;
        tx.table_mut::<Repos>().insert(y)?;
        tx.table_mut::<Teams>().insert(team(30, 1, Some(31)))?;
        tx.table_mut::<Teams>().insert(team(31, 1, Some(30)))?;
        tx.table_mut::<Accounts>().insert(account(3, "bot"))?;
        tx.table_mut::<Apps>().insert(app(40, 1, 3))?;
        tx.table_mut::<Apps>().insert(app(41, 3, 1))?;
        Ok(())
    })
    .unwrap();

    // When the account is deleted
    s.update(|tx| {
        let octo = tx.table::<Accounts>().get(1).cloned().unwrap();
        tx.delete(&Deleted::Account(octo))
    })
    .unwrap();

    // Then the deletion ends, each entity went once, and only the other account stays
    s.view(|tx| {
        let mut notes = tx.table::<Notes>().0.clone();
        notes.sort();
        assert_eq!(
            notes,
            [
                "account 1 true",
                "account 3 true",
                "repo 10 true",
                "repo 11 true",
                "repo 20 true",
                "repo 21 true",
                "team 30 true",
                "team 31 true",
            ]
        );
        let accounts: Vec<i64> = tx.table::<Accounts>().iter().map(|a| a.id).collect();
        assert_eq!(accounts, [2]);
        let repos: Vec<i64> = tx.table::<Repos>().iter().map(|r| r.id).collect();
        assert_eq!(repos, [12]);
        assert_eq!(tx.table::<Teams>().iter().count(), 0);
        assert_eq!(tx.table::<Apps>().iter().count(), 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_fork_cycle_lists_and_counts_each_repository_below_it_once() {
    // Given two repositories that are forks of each other, a fork of the second, and a
    // repository outside their network
    let s = store();
    s.update(|tx| {
        tx.table_mut::<Accounts>().insert(account(1, "octo"))?;
        let mut x = repo(20, 1, "x");
        x.fork_of = Some(21);
        let mut y = repo(21, 1, "y");
        y.fork_of = Some(20);
        let mut z = repo(22, 1, "z");
        z.fork_of = Some(21);
        for repo in [x, y, z, repo(23, 1, "other")] {
            tx.table_mut::<Repos>().insert(repo)?;
        }
        Ok(())
    })
    .unwrap();

    // When the network below each repository of the cycle and its fork count are read
    // Then each lists the three repositories of the network once and counts the other two
    s.view(|tx| {
        let repos = tx.table::<Repos>();
        for id in [20, 21] {
            assert_eq!(repos.network_below(id), [20, 21, 22], "below {id}");
            assert_eq!(repos.fork_count_below(id), 2, "below {id}");
        }
        assert_eq!(repos.network_below(22), [22]);
        assert_eq!(repos.fork_count_below(22), 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn deleting_a_team_of_a_parent_cycle_deletes_the_cycle_and_the_teams_under_it() {
    // Given two teams that are parents of each other, and a third team under the first
    let s = deleting(note_deletion);
    s.update(|tx| {
        tx.table_mut::<Teams>().insert(team(29, 1, Some(30)))?;
        tx.table_mut::<Teams>().insert(team(30, 1, Some(31)))?;
        tx.table_mut::<Teams>().insert(team(31, 1, Some(30)))?;
        Ok(())
    })
    .unwrap();

    // When the first team of the cycle is deleted
    s.update(|tx| {
        let first = tx.table::<Teams>().get(30).cloned().unwrap();
        tx.delete(&Deleted::Team(first))
    })
    .unwrap();

    // Then each of the three teams went once
    s.view(|tx| {
        let mut notes = tx.table::<Notes>().0.clone();
        notes.sort();
        assert_eq!(notes, ["team 29 true", "team 30 true", "team 31 true"]);
        assert_eq!(tx.table::<Teams>().iter().count(), 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn deleting_an_account_deletes_a_deep_chain_of_app_bots_deepest_first() {
    // Given an app of the account whose bot owns an app whose bot owns an app, and so on,
    // deeper than a call per bot fits in a stack
    const DEPTH: i64 = 10_000;
    let s = deleting(note_deletion);
    s.update(|tx| {
        for level in 1..=DEPTH {
            let bot = 1_000 + level;
            let owner = if level == 1 { 1 } else { bot - 1 };
            tx.table_mut::<Accounts>()
                .insert(account(bot, &format!("bot-{level}")))?;
            tx.table_mut::<Apps>()
                .insert(app(100_000 + level, owner, bot))?;
        }
        Ok(())
    })
    .unwrap();

    // When the account is deleted
    s.update(|tx| {
        let octo = tx.table::<Accounts>().get(1).cloned().unwrap();
        tx.delete(&Deleted::Account(octo))
    })
    .unwrap();

    // Then the account's repositories went first, then each bot before the owner of its app,
    // and only the other account stays
    let bots = (1_001..=1_000 + DEPTH)
        .rev()
        .map(|id| format!("account {id} true"));
    let expected: Vec<String> = ["repo 10 true".to_owned(), "repo 11 true".to_owned()]
        .into_iter()
        .chain(bots)
        .chain(["account 1 true".to_owned()])
        .collect();
    s.view(|tx| {
        assert_eq!(tx.table::<Notes>().0, expected);
        let accounts: Vec<i64> = tx.table::<Accounts>().iter().map(|a| a.id).collect();
        assert_eq!(accounts, [2]);
        assert_eq!(tx.table::<Apps>().iter().count(), 0);
        Ok(())
    })
    .unwrap();
}

fn app(id: i64, owner_id: i64, bot_id: i64) -> App {
    App {
        id,
        node_id: node_id::entity(node_id::APP, id),
        slug: format!("app-{id}"),
        name: format!("App {id}"),
        owner_id,
        bot_id,
        description: None,
        external_url: String::new(),
        client_id: format!("Iv1.app{id}"),
        client_secret: String::new(),
        public_key_pem: String::new(),
        private_key_pem: None,
        webhook: None,
        permissions: BTreeMap::new(),
        events: Vec::new(),
        device_flow: false,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn issue(id: i64, repo_id: i64, assignee_ids: Vec<i64>) -> Issue {
    Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id,
        number: 1,
        title: "todo".to_owned(),
        body: None,
        user_id: 2,
        state: IssueState::Open,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: Vec::new(),
        assignee_ids,
        closed_by: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        closed_at: None,
        last_edited_at: None,
        pull: None,
    }
}

#[test]
fn deleting_an_account_drops_what_names_it_or_its_app_bots_and_grants_on_its_repositories() {
    // Given octo's App, whose bot and octo share another account's team, repository, issue and
    // organization with carol, and a team of that account that grants octo's repository
    let s = deleting(note_deletion);
    let member = |user_id| TeamMember {
        user_id,
        role: TeamRole::Member,
    };
    let collaborator = |user_id| Collaborator {
        user_id,
        role: RepoRole::Write,
    };
    let membership = |id, user_id| Membership {
        id,
        org_id: 2,
        user_id,
        role: OrgRole::Member,
        state: MembershipState::Active,
    };
    s.update(|tx| {
        tx.table_mut::<Accounts>()
            .insert(account(3, "app-50[bot]"))?;
        tx.table_mut::<Accounts>().insert(account(4, "carol"))?;
        tx.table_mut::<Apps>().insert(app(50, 1, 3))?;
        let mut shared = team(200, 2, None);
        shared.members = vec![member(1), member(3), member(4)];
        shared.repos = [10, 12]
            .map(|repo_id| TeamRepo {
                repo_id,
                role: RepoRole::Read,
            })
            .into();
        tx.table_mut::<Teams>().insert(shared)?;
        let mut kept = tx.table::<Repos>().get(12).map(|r| (**r).clone()).unwrap();
        kept.collaborators = vec![collaborator(1), collaborator(3), collaborator(4)];
        tx.table_mut::<Repos>().replace(kept)?;
        tx.table_mut::<Issues>()
            .insert(issue(300, 12, vec![3, 1, 4]))?;
        for (id, user_id) in [(400, 1), (401, 3), (402, 4)] {
            tx.table_mut::<Memberships>()
                .insert(membership(id, user_id))?;
        }
        Ok(())
    })
    .unwrap();

    // When octo is deleted
    s.update(|tx| {
        let octo = tx.table::<Accounts>().get(1).cloned().unwrap();
        tx.delete(&Deleted::Account(octo))
    })
    .unwrap();

    // Then the bot went as its own deletion before octo, and neither octo, the bot nor octo's
    // repositories are named anywhere, while carol and the other repository stay
    s.view(|tx| {
        assert_eq!(
            tx.table::<Notes>().0,
            [
                "repo 10 true",
                "repo 11 true",
                "account 3 true",
                "account 1 true"
            ]
        );
        let accounts: Vec<i64> = tx.table::<Accounts>().iter().map(|a| a.id).collect();
        assert_eq!(accounts, [2, 4]);
        assert!(tx.table::<Apps>().get(50).is_none());
        let shared = tx.table::<Teams>().get(200).unwrap();
        assert_eq!(shared.members, [member(4)]);
        let granted: Vec<i64> = shared.repos.iter().map(|r| r.repo_id).collect();
        assert_eq!(granted, [12]);
        let kept = tx.table::<Repos>().get(12).unwrap();
        assert_eq!(kept.collaborators, [collaborator(4)]);
        assert_eq!(tx.table::<Issues>().get(300).unwrap().assignee_ids, [4]);
        let members: Vec<i64> = tx
            .table::<Memberships>()
            .iter()
            .map(|m| m.user_id)
            .collect();
        assert_eq!(members, [4]);
        Ok(())
    })
    .unwrap();
}

fn environment(id: i64, repo_id: i64, name: &str) -> Environment {
    Environment {
        id,
        node_id: node_id::entity(node_id::ENVIRONMENT, id),
        repo_id,
        name: name.into(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

#[test]
fn deleting_an_environment_drops_its_row_and_keeps_other_environments() {
    // Given two environments of a repository
    let s = deleting(note_deletion);
    s.update(|tx| {
        tx.table_mut::<Environments>()
            .insert(environment(20, 10, "staging"))?;
        tx.table_mut::<Environments>()
            .insert(environment(21, 10, "production"))?;
        Ok(())
    })
    .unwrap();

    // When one is deleted
    s.update(|tx| {
        let staging = tx
            .table::<Environments>()
            .by_name(10, "STAGING")
            .cloned()
            .unwrap();
        tx.delete(&Deleted::Environment(staging))
    })
    .unwrap();

    // Then the subscriber saw it before it went, and the other environment stays
    s.view(|tx| {
        assert_eq!(tx.table::<Notes>().0, ["environment 20 true"]);
        let kept: Vec<i64> = tx.table::<Environments>().iter().map(|e| e.id).collect();
        assert_eq!(kept, [21]);
        Ok(())
    })
    .unwrap();
}

fn installation(id: i64, app_id: i64, account_id: i64) -> Installation {
    Installation {
        id,
        node_id: format!("I_{id}"),
        app_id,
        account_id,
        repository_selection: RepositorySelection::All,
        repo_ids: Vec::new(),
        permissions: BTreeMap::new(),
        events: Vec::new(),
        suspended_at: None,
        suspended_by: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn installation_token(id: i64, installation_id: i64) -> Token {
    Token {
        id,
        token: format!("ghs_{id}"),
        kind: TokenKind::Installation,
        app_id: None,
        installation_id: Some(installation_id),
        user_id: None,
        repo_ids: None,
        permissions: BTreeMap::new(),
        scopes: Vec::new(),
        expires_at: None,
        revoked: false,
        owner_seeded: false,
        created_at: Timestamp::SEED,
    }
}

fn installed(s: &Store) {
    s.update(|tx| {
        tx.table_mut::<Apps>().insert(app(90, 2, 91))?;
        let mut installations = tx.table_mut::<Installations>();
        installations.insert(installation(30, 90, 1))?;
        installations.insert(installation(31, 90, 2))?;
        let mut tokens = tx.table_mut::<Tokens>();
        tokens.insert(installation_token(40, 30))?;
        tokens.insert(installation_token(41, 31))?;
        tokens.insert(Token {
            installation_id: None,
            user_id: Some(30),
            ..installation_token(42, 30)
        })?;
        Ok(())
    })
    .unwrap();
}

fn installations_and_tokens(s: &Store) -> (Vec<i64>, Vec<i64>) {
    s.view(|tx| {
        Ok((
            tx.table::<Installations>().iter().map(|i| i.id).collect(),
            tx.table::<Tokens>().iter().map(|t| t.id).collect(),
        ))
    })
    .unwrap()
}

#[test]
fn deleting_an_installation_drops_its_row_and_tokens_and_keeps_other_installations() {
    // Given two installations of one App, each with a token, and a token of a user whose ID
    // is the ID of the first installation
    let s = deleting(note_deletion);
    installed(&s);

    // When one is deleted
    s.update(|tx| {
        let doomed = tx.table::<Installations>().get(30).cloned().unwrap();
        tx.delete(&Deleted::Installation(doomed))
    })
    .unwrap();

    // Then the subscriber saw its row, and it went with its token while the other installation
    // and the user's token stay
    s.view(|tx| {
        assert_eq!(tx.table::<Notes>().0, ["installation 30 true"]);
        Ok(())
    })
    .unwrap();
    assert_eq!(installations_and_tokens(&s), (vec![31], vec![41, 42]));
}

#[test]
fn deleting_an_account_deletes_its_installations_before_it() {
    // Given two accounts, each with an installation and a token of it
    let s = deleting(note_deletion);
    installed(&s);

    // When the first account is deleted
    s.update(|tx| {
        let octo = tx.table::<Accounts>().get(1).cloned().unwrap();
        tx.delete(&Deleted::Account(octo))
    })
    .unwrap();

    // Then its installation went as its own deletion before the account
    s.view(|tx| {
        assert_eq!(
            tx.table::<Notes>().0,
            [
                "repo 10 true",
                "repo 11 true",
                "installation 30 true",
                "account 1 true"
            ]
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(installations_and_tokens(&s), (vec![31], vec![41, 42]));
}

#[test]
fn deleting_the_owner_of_an_app_deletes_its_installations_on_other_accounts() {
    // Given account 2, which owns the App installed on account 1 and on itself
    let s = deleting(note_deletion);
    installed(&s);

    // When account 2 is deleted
    s.update(|tx| {
        let owner = tx.table::<Accounts>().get(2).cloned().unwrap();
        tx.delete(&Deleted::Account(owner))
    })
    .unwrap();

    // Then both installations of its App went with it, each as its own deletion before it, and
    // only the token of the user is left
    s.view(|tx| {
        assert_eq!(
            tx.table::<Notes>().0,
            [
                "repo 12 true",
                "installation 31 true",
                "installation 30 true",
                "account 2 true"
            ]
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(installations_and_tokens(&s), (vec![], vec![42]));
}

#[test]
fn deleting_a_bot_account_deletes_the_installations_on_it() {
    // Given a bot account with an installation on it and a token of that installation
    let s = deleting(note_deletion);
    s.update(|tx| {
        tx.table_mut::<Accounts>().insert(Account {
            kind: AccountKind::Bot,
            ..account(3, "worker[bot]")
        })?;
        tx.table_mut::<Apps>().insert(app(90, 2, 91))?;
        tx.table_mut::<Installations>()
            .insert(installation(32, 90, 3))?;
        tx.table_mut::<Tokens>()
            .insert(installation_token(43, 32))?;
        Ok(())
    })
    .unwrap();

    // When the bot account is deleted
    s.update(|tx| {
        let bot = tx.table::<Accounts>().get(3).cloned().unwrap();
        tx.delete(&Deleted::Account(bot))
    })
    .unwrap();

    // Then its installation and the token went with it
    assert_eq!(installations_and_tokens(&s), (vec![], vec![]));
}

#[test]
fn deleting_a_repository_deletes_its_environments_first() {
    // Given an environment in each of two repositories
    let s = deleting(note_deletion);
    s.update(|tx| {
        tx.table_mut::<Environments>()
            .insert(environment(20, 10, "staging"))?;
        tx.table_mut::<Environments>()
            .insert(environment(21, 12, "staging"))?;
        Ok(())
    })
    .unwrap();

    // When the first repository is deleted
    s.update(|tx| {
        let repo = tx.table::<Repos>().get(10).cloned().unwrap();
        tx.delete(&Deleted::Repo(repo))
    })
    .unwrap();

    // Then its environment went as its own deletion, and the other repository keeps its own
    s.view(|tx| {
        assert_eq!(
            tx.table::<Notes>().0,
            ["environment 20 true", "repo 10 true"]
        );
        let kept: Vec<i64> = tx.table::<Environments>().iter().map(|e| e.id).collect();
        assert_eq!(kept, [21]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_subscriber_that_refuses_a_deletion_rolls_the_transaction_back() {
    // Given a subscriber that refuses every deletion
    let s = deleting(refuse_deletion);

    // When a repository is deleted
    let refused = s.update(|tx| {
        let repo = tx.table::<Repos>().get(10).cloned().unwrap();
        tx.delete(&Deleted::Repo(repo))
    });

    // Then the deletion fails and the repository stays
    assert_eq!(refused.unwrap_err().status, 422);
    assert!(
        s.view(|tx| Ok(tx.table::<Repos>().get(10).is_some()))
            .unwrap()
    );
}
