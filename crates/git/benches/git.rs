#![expect(clippy::unwrap_used, reason = "a benchmark stops on a setup failure")]

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use hubdouble_git::{
    Ancestry, Commit, EntryMode, FileChange, Git, GitBuilder, ObjectData, ObjectId, RefChange,
    Signature,
};
use hubdouble_model::{Account, AccountKind, Repo, Timestamp, Visibility, node_id};
use hubdouble_store::{Accounts, Repos, Store, StoreBuilder};

const OWNER: i64 = 1;
const REPO: i64 = 2;

fn account() -> Account {
    Account {
        id: 1,
        node_id: node_id::entity(node_id::USER, 1),
        login: "owner".to_owned(),
        kind: AccountKind::User,
        name: None,
        email: Some("seed@hubdouble.invalid".to_owned()),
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

fn repo() -> Repo {
    Repo {
        id: REPO,
        node_id: node_id::entity(node_id::REPOSITORY, REPO),
        owner_id: 1,
        name: "r".to_owned(),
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

fn setup() -> (Store, Git) {
    let mut builder = StoreBuilder::new();
    let git = GitBuilder::new(&mut builder).build();
    let store = builder.build();
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(account())?;
            tx.table_mut::<Repos>().insert(repo())?;
            Ok(())
        })
        .unwrap();
    (store, git)
}

fn files(round: usize, count: usize) -> Vec<FileChange> {
    spread(round, count, 10)
}

fn spread(round: usize, count: usize, dirs: usize) -> Vec<FileChange> {
    (0..count)
        .map(|i| FileChange::Write {
            path: format!("dir{}/file{i}.txt", i % dirs),
            data: format!("line one\nround {round} file {i}\n")
                .as_bytes()
                .into(),
            mode: EntryMode::File,
        })
        .collect()
}

fn commit(store: &Store, git: &Git, branch: &str, changes: &[FileChange]) -> ObjectId {
    store
        .update(|tx| {
            let parent = git
                .resolve_ref(tx, REPO, &format!("refs/heads/{branch}"))
                .ok();
            let me = Signature::seed();
            Ok(git.commit(
                tx, REPO, OWNER, branch, parent, changes, "change", &me, &me, false,
            )?)
        })
        .unwrap()
}

fn bench(c: &mut Criterion) {
    let (store, git) = setup();
    let base = commit(&store, &git, "main", &files(0, 100));

    let mut round = 0;
    c.bench_function("git_commit_100_file_change", |b| {
        b.iter_batched(
            || {
                round += 1;
                files(round, 100)
            },
            |changes| commit(&store, &git, "main", &changes),
            BatchSize::SmallInput,
        );
    });

    let (left, right) = branches(c, &store, &git, base);

    c.bench_function("git_resolve_ref", |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(git.resolve_ref(tx, REPO, black_box("main"))?))
                .unwrap()
        });
    });

    for i in 0..5000 {
        commit(&store, &git, "main", &files(10_000 + i, 1));
    }
    let main = store
        .view(|tx| Ok(git.resolve_ref(tx, REPO, "refs/heads/main")?))
        .unwrap();
    store
        .update(|tx| {
            Ok(git.update_ref(tx, REPO, OWNER, "refs/heads/topic", None, Some(main), false)?)
        })
        .unwrap();
    let topic = commit(&store, &git, "topic", &files(99_999, 1));
    c.bench_function("git_log_whole_5000_commit_history", |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(git.log(tx, REPO, black_box(main), false, usize::MAX)?))
                .unwrap()
        });
    });
    c.bench_function(
        "git_exclusive_commits_of_a_new_branch_on_5000_commits",
        |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        Ok(git.exclusive_commits(
                            tx,
                            REPO,
                            black_box(topic),
                            &[main, left, right],
                        )?)
                    })
                    .unwrap()
            });
        },
    );
    roots(c, (&store, &git), base, (main, topic));
}

fn roots(
    c: &mut Criterion,
    (store, git): (&Store, &Git),
    base: ObjectId,
    (main, topic): (ObjectId, ObjectId),
) {
    let tree = match store
        .view(|tx| Ok(git.object(tx, REPO, main)?))
        .unwrap()
        .data
    {
        ObjectData::Commit(commit) => commit.tree,
        _ => panic!("{main} is not a commit"),
    };
    let root = |message: String| write(store, git, &commit_of(tree, Vec::new(), message));
    let second = (0..u32::MAX)
        .map(|n| root(format!("root {n}\n")))
        .find(|id| *id < base)
        .unwrap();
    let merged = write(store, git, &commit_of(tree, vec![main, second], "merge\n"));
    c.bench_function(
        "git_shares_history_of_a_branch_and_a_base_that_merged_a_smaller_second_root_over_5000_commits",
        |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        Ok(Ancestry::new(REPO, merged).shares_history(tx, git, black_box(topic))?)
                    })
                    .unwrap()
            });
        },
    );
    let crowd = std::iter::once(main)
        .chain((0..64).map(|n| root(format!("crowd {n}\n"))))
        .collect();
    let crowded = write(store, git, &commit_of(tree, crowd, "crowd\n"));
    let left = write(store, git, &commit_of(tree, vec![crowded], "left\n"));
    let right = write(store, git, &commit_of(tree, vec![crowded], "right\n"));
    c.bench_function(
        "git_shares_history_of_two_branches_after_a_merge_of_65_root_commits_over_5000_commits",
        |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        Ok(Ancestry::new(REPO, right).shares_history(tx, git, black_box(left))?)
                    })
                    .unwrap()
            });
        },
    );
    let orphans = (0..2000).map(|n| root(format!("orphan {n}\n"))).collect();
    let octopus = commit_of(tree, orphans, "octopus\n");
    c.bench_function("git_write_a_merge_of_2000_root_commits", |b| {
        b.iter(|| write(store, git, black_box(&octopus)));
    });
}

fn commit_of(tree: ObjectId, parents: Vec<ObjectId>, message: impl Into<String>) -> Commit {
    Commit {
        tree,
        parents,
        author: Signature::seed(),
        committer: Signature::seed(),
        message: message.into(),
        gpg_signature: None,
    }
}

fn write(store: &Store, git: &Git, commit: &Commit) -> ObjectId {
    store
        .update(|tx| Ok(git.write_commit(tx, REPO, commit)?))
        .unwrap()
}

fn branches(c: &mut Criterion, store: &Store, git: &Git, base: ObjectId) -> (ObjectId, ObjectId) {
    for branch in ["refs/heads/left", "refs/heads/right"] {
        store
            .update(|tx| Ok(git.update_ref(tx, REPO, OWNER, branch, None, Some(base), false)?))
            .unwrap();
    }
    let (mut left, mut right, mut middle) = (base, base, base);
    for i in 0..50 {
        left = commit(store, git, "left", &files(1000 + i, 3));
        right = commit(store, git, "right", &files(2000 + i, 3));
        if i == 24 {
            middle = left;
        }
    }
    let advance = RefChange {
        repo_id: REPO,
        sender: OWNER,
        name: "refs/heads/left".to_owned(),
        old: Some(base),
        new: Some(left),
        forced: false,
    };
    c.bench_function("git_newly_reachable_50_commit_fast_forward", |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(git.newly_reachable_commits(tx, black_box(&advance))?))
                .unwrap()
        });
    });
    c.bench_function("git_compare_two_50_commit_branches", |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(git.compare(tx, REPO, black_box(left), black_box(right))?))
                .unwrap()
        });
    });
    c.bench_function("git_merge_base_of_two_50_commit_branches", |b| {
        b.iter(|| {
            store
                .view(|tx| Ok(git.merge_base(tx, REPO, black_box(left), black_box(right))?))
                .unwrap()
        });
    });
    c.bench_function(
        "git_changes_within_a_base_that_takes_25_of_50_commits",
        |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        Ok(git.changes_within(
                            tx,
                            REPO,
                            black_box(base),
                            black_box(middle),
                            black_box(left),
                        )?)
                    })
                    .unwrap()
            });
        },
    );
    (left, right)
}

fn renames(c: &mut Criterion) {
    let into_one: fn(&str) -> String = |path| format!("moved/{path}");
    let out_of_each: fn(&str) -> String = |path| path.replacen("dir", "new", 1);
    for (name, count, dirs, to) in [
        (
            "git_mergeable_with_100_edits_through_a_rename_of_1000_files",
            1000,
            10,
            into_one,
        ),
        (
            "git_mergeable_with_100_edits_through_renames_out_of_1000_directories",
            2000,
            1000,
            out_of_each,
        ),
    ] {
        rename_merge(c, name, &spread(0, count, dirs), to, spread(1, 100, dirs));
    }
    let empty: Vec<FileChange> = (0..10_000)
        .map(|i| FileChange::Write {
            path: format!("dir{}/file{i}.txt", i % 10),
            data: b"".as_slice().into(),
            mode: EntryMode::File,
        })
        .collect();
    rename_merge(
        c,
        "git_mergeable_with_100_edits_through_a_rename_of_10000_empty_files",
        &empty,
        |path| format!("moved/{}", path.replace("file", "item")),
        spread(1, 100, 10),
    );
}

fn rename_merge(
    c: &mut Criterion,
    name: &str,
    base: &[FileChange],
    to: fn(&str) -> String,
    edits: Vec<FileChange>,
) {
    let (store, git) = setup();
    let renaming: Vec<FileChange> = base
        .iter()
        .flat_map(|write| match write {
            FileChange::Write { path, data, mode } => vec![
                FileChange::Delete { path: path.clone() },
                FileChange::Write {
                    path: to(path),
                    data: data.clone(),
                    mode: *mode,
                },
            ],
            FileChange::Delete { path } => vec![FileChange::Delete { path: path.clone() }],
        })
        .collect();
    let base = commit(&store, &git, "main", base);
    for branch in ["refs/heads/moved", "refs/heads/edited"] {
        store
            .update(|tx| Ok(git.update_ref(tx, REPO, OWNER, branch, None, Some(base), false)?))
            .unwrap();
    }
    let moved = commit(&store, &git, "moved", &renaming);
    let adds = (0..10).map(|i| FileChange::Write {
        path: format!("dir{i}/sub/new.txt"),
        data: b"new\n".as_slice().into(),
        mode: EntryMode::File,
    });
    let edited = commit(
        &store,
        &git,
        "edited",
        &edits.into_iter().chain(adds).collect::<Vec<_>>(),
    );
    let mergeable = || {
        store
            .view(|tx| Ok(git.mergeable(tx, REPO, black_box(moved), black_box(edited))?))
            .unwrap()
    };
    assert!(mergeable());
    c.bench_function(name, |b| b.iter(mergeable));
}

criterion_group!(benches, bench, renames);
criterion_main!(benches);
