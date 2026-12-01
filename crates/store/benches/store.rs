#![expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use hubdouble_model::{
    Account, AccountKind, ApiError, Repo, SquashMergeCommitMessage, SquashMergeCommitTitle,
    Timestamp, Visibility, node_id,
};
use hubdouble_store::{Accounts, Deleted, Repos, StoreBuilder};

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

criterion_group!(benches, bench);
criterion_main!(benches);
