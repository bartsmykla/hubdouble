#![expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]

use std::collections::BTreeMap;
use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use hubdouble_model::{
    Account, AccountKind, ApiError, App, Issue, IssueState, MAX_BODY_CHARS, Pull, PullRef, Repo,
    SquashMergeCommitMessage, SquashMergeCommitTitle, Team, TeamPrivacy, Timestamp, Visibility,
    node_id,
};
use hubdouble_store::{Accounts, Apps, Deleted, Issues, Repos, StoreBuilder, Teams};

fn account(id: i64) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: format!("user{id}"),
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

fn private_repo(id: i64, owner_id: i64, fork_of: Option<i64>) -> Repo {
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id,
        name: "demo".into(),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Private,
        fork_of,
        default_branch: "main".into(),
        archived: false,
        disabled: false,
        is_template: false,
        has_issues: true,
        has_projects: false,
        has_wiki: false,
        has_discussions: false,
        allow_merge_commit: true,
        allow_squash_merge: true,
        allow_rebase_merge: true,
        squash_merge_commit_title: SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        pushed_at: None,
    }
}

fn bench(c: &mut Criterion) {
    let store = StoreBuilder::new().build();
    store
        .update(|tx| {
            for _ in 0..1000 {
                let id = tx.next_id();
                tx.table_mut::<Accounts>().insert(account(id))?;
            }
            Ok(())
        })
        .unwrap();

    c.bench_function("store_view_lookup_by_id", |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(tx.table::<Accounts>().get(black_box(500)).map(|a| a.id)))
                .unwrap()
        });
    });
    c.bench_function("store_update_replace_one_row", |b| {
        b.iter(|| {
            store
                .update(|tx| {
                    Ok(tx
                        .table_mut::<Accounts>()
                        .replace(account(black_box(500)))?
                        .is_some())
                })
                .unwrap()
        });
    });
    fork_chain_deletion(c);
    team_chain_deletion(c);
    pull_with_a_long_body(c);
}

fn fork_chain_deletion(c: &mut Criterion) {
    let store = StoreBuilder::new().build();
    let root = store
        .update(|tx| {
            let mut parent = None;
            let mut root = None;
            for _ in 0..1000 {
                let owner = tx.next_id();
                tx.table_mut::<Accounts>().insert(account(owner))?;
                let id = tx.next_id();
                let repo = tx
                    .table_mut::<Repos>()
                    .insert(private_repo(id, owner, parent))?;
                root.get_or_insert(repo);
                parent = Some(id);
            }
            Ok(root)
        })
        .unwrap()
        .unwrap();
    c.bench_function(
        "store_delete_a_private_repository_with_a_chain_of_999_private_forks",
        |b| {
            b.iter(|| {
                store
                    .update(|tx| {
                        tx.delete(&Deleted::Repo(black_box(root.clone())))?;
                        Err::<(), _>(ApiError::not_found())
                    })
                    .unwrap_err()
            });
        },
    );
}

fn team(id: i64, org_id: i64, parent_id: Option<i64>) -> Team {
    Team {
        id,
        node_id: node_id::entity(node_id::TEAM, id),
        org_id,
        name: format!("team{id}"),
        slug: format!("team{id}"),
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

fn issue(id: i64, repo_id: i64, number: i64, user_id: i64) -> Issue {
    Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id,
        number,
        title: format!("issue {number}"),
        body: None,
        user_id,
        state: IssueState::Open,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: Vec::new(),
        assignee_ids: Vec::new(),
        closed_by: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        closed_at: None,
        last_edited_at: None,
        pull: None,
    }
}

fn pull_with_a_long_body(c: &mut Criterion) {
    let side = PullRef {
        repo_id: Some(2),
        ref_name: "main".into(),
        sha: "0".repeat(40),
    };
    let words = "fixes #12 see the log line ".repeat(MAX_BODY_CHARS / 27);
    let pull = Issue {
        body: Some(words),
        pull: Some(Pull {
            id: 4,
            node_id: node_id::entity(node_id::PULL_REQUEST, 4),
            head: side.clone(),
            base: side,
            draft: false,
            merged_at: None,
            merge_commit_sha: None,
            merged_by: None,
            mergeable: None,
            rebaseable: None,
            maintainer_can_modify: false,
            requested_reviewers: Vec::new(),
            requested_teams: Vec::new(),
        }),
        ..issue(3, 2, 1, 1)
    };
    let store = StoreBuilder::new().build();
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(account(1))?;
            tx.table_mut::<Repos>().insert(private_repo(2, 1, None))?;
            tx.table_mut::<Issues>().insert(pull.clone())?;
            Ok(())
        })
        .unwrap();
    c.bench_function(
        "store_replace_a_pull_request_keeping_its_64_kib_body",
        |b| {
            b.iter(|| {
                store
                    .update(|tx| {
                        Ok(tx
                            .table_mut::<Issues>()
                            .replace(black_box(pull.clone()))?
                            .is_some())
                    })
                    .unwrap()
            });
        },
    );
    let edited = Issue {
        body: pull.body.as_ref().map(|b| b.replace("see", "saw")),
        ..pull.clone()
    };
    c.bench_function("store_edit_a_64_kib_pull_request_body_and_back", |b| {
        b.iter(|| {
            store
                .update(|tx| {
                    let mut table = tx.table_mut::<Issues>();
                    table.replace(black_box(edited.clone()))?;
                    Ok(table.replace(black_box(pull.clone()))?.is_some())
                })
                .unwrap()
        });
    });
}

fn team_chain_deletion(c: &mut Criterion) {
    let store = StoreBuilder::new().build();
    let root = store
        .update(|tx| {
            let org = tx.next_id();
            tx.table_mut::<Accounts>().insert(account(org))?;
            let repo = tx.next_id();
            tx.table_mut::<Repos>()
                .insert(private_repo(repo, org, None))?;
            for number in 1..=1000 {
                let id = tx.next_id();
                tx.table_mut::<Issues>()
                    .insert(issue(id, repo, number, org))?;
            }
            let mut parent = None;
            let mut root = None;
            for _ in 0..1000 {
                let id = tx.next_id();
                let team = tx.table_mut::<Teams>().insert(team(id, org, parent))?;
                root.get_or_insert(team);
                parent = Some(id);
            }
            Ok(root)
        })
        .unwrap()
        .unwrap();
    c.bench_function(
        "store_delete_a_team_with_a_chain_of_999_child_teams_beside_1000_issues",
        |b| {
            b.iter(|| {
                store
                    .update(|tx| {
                        tx.delete(&Deleted::Team(black_box(root.clone())))?;
                        Err::<(), _>(ApiError::not_found())
                    })
                    .unwrap_err()
            });
        },
    );
}

fn app(id: i64, owner_id: i64, bot_id: i64) -> App {
    App {
        id,
        node_id: node_id::entity(node_id::APP, id),
        slug: format!("app{id}"),
        name: format!("app{id}"),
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

fn org_deletion(c: &mut Criterion) {
    let store = StoreBuilder::new().build();
    let org = store
        .update(|tx| {
            let org = tx.next_id();
            let other = tx.next_id();
            tx.table_mut::<Accounts>().insert(account(org))?;
            tx.table_mut::<Accounts>().insert(account(other))?;
            let kept = tx.next_id();
            tx.table_mut::<Repos>()
                .insert(private_repo(kept, other, None))?;
            for number in 1..=10_000 {
                let id = tx.next_id();
                tx.table_mut::<Issues>()
                    .insert(issue(id, kept, number, other))?;
            }
            for _ in 0..1000 {
                let id = tx.next_id();
                tx.table_mut::<Repos>().insert(Repo {
                    name: format!("repo{id}"),
                    ..private_repo(id, org, None)
                })?;
                let team_id = tx.next_id();
                tx.table_mut::<Teams>().insert(team(team_id, other, None))?;
            }
            for _ in 0..100 {
                let bot = tx.next_id();
                tx.table_mut::<Accounts>().insert(Account {
                    kind: AccountKind::Bot,
                    ..account(bot)
                })?;
                let id = tx.next_id();
                tx.table_mut::<Apps>().insert(app(id, org, bot))?;
            }
            Ok(tx.table::<Accounts>().get(org).cloned())
        })
        .unwrap()
        .unwrap();
    c.bench_function(
        "store_delete_an_organization_of_100_apps_and_1000_repositories_beside_10000_issues_and_1000_teams",
        |b| {
            b.iter(|| {
                store
                    .update(|tx| {
                        tx.delete(&Deleted::Account(black_box(org.clone())))?;
                        Err::<(), _>(ApiError::not_found())
                    })
                    .unwrap_err()
            });
        },
    );
}

criterion_group!(benches, bench, org_deletion);
criterion_main!(benches);
