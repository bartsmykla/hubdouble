use std::sync::Arc;

use hubdouble_model::{
    Account, AccountKind, ApiError, Config, ManualClock, Repo, Timestamp, Visibility, node_id,
};
use hubdouble_store::{Accounts, Deleted, Repos, Store, StoreBuilder, Table, TxMut};
use pgp::composed::{Deserializable, DetachedSignature, SignedPublicKey};
use serde_json::{Value, json};

use crate::odb::Networks;
use crate::{
    Ancestry, Archive, ArchiveFormat, Commit, EntryMode, FileChange, FileStatus, Git, GitBuilder,
    GitError, ObjectData, ObjectId, ObjectKind, ReadJobs, RefChange, RefSubscriber, Signature,
    SignatureState, Tag, TreeEntry, archive_commit,
};

const ORG: i64 = 1;
const ALICE: i64 = 2;
const REPO: i64 = 10;
const FORK: i64 = 11;
const OTHER: i64 = 12;
const MERGE_TIME: Timestamp = Timestamp(1_767_229_200);

#[derive(Clone, Default)]
struct Seen(Vec<RefChange>);

impl Table for Seen {}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a ref subscriber returns a Result"
)]
fn record(tx: &mut TxMut<'_>, _: &Git, change: &RefChange) -> Result<(), ApiError> {
    tx.table_mut::<Seen>().get_mut().0.push(change.clone());
    Ok(())
}

#[derive(Clone, Default)]
struct Ran(Vec<(i64, u64)>);

impl Table for Ran {}

#[expect(clippy::unnecessary_wraps, reason = "a read job returns a Result")]
fn mark(tx: &mut TxMut<'_>, _: &Git, id: i64, generation: u64) -> Result<(), ApiError> {
    tx.table_mut::<Ran>().get_mut().0.push((id, generation));
    Ok(())
}

fn refuse_blocked(_: &mut TxMut<'_>, _: &Git, change: &RefChange) -> Result<(), ApiError> {
    if change.name.contains("blocked") {
        return Err(ApiError::forbidden("blocked"));
    }
    Ok(())
}

fn account(id: i64, login: &str, kind: AccountKind, email: Option<&str>) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.to_owned(),
        kind,
        name: None,
        email: email.map(str::to_owned),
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

fn repo(id: i64, owner_id: i64, name: &str, fork_of: Option<i64>) -> Repo {
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id,
        name: name.to_owned(),
        description: Some("the repo".to_owned()),
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Private,
        fork_of,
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

struct Fx {
    store: Store,
    git: Git,
}

fn fixture_with(subscribers: &[RefSubscriber]) -> Fx {
    let mut builder = StoreBuilder::new();
    builder.register_table::<Seen>().register_table::<Ran>();
    let mut git = GitBuilder::new(&mut builder);
    git.on_ref_update(record);
    for s in subscribers {
        git.on_ref_update(*s);
    }
    git.clock(Arc::new(ManualClock::new(MERGE_TIME)));
    let config = Config {
        web_url: "https://github.com".to_owned(),
        ..Config::default()
    };
    let fx = Fx {
        store: builder.build_with(Arc::new(config)),
        git: git.build(),
    };
    fx.store
        .update(|tx| {
            let mut accounts = tx.table_mut::<Accounts>();
            accounts.insert(account(ORG, "octo-org", AccountKind::Organization, None))?;
            accounts.insert(account(
                ALICE,
                "alice",
                AccountKind::User,
                Some("alice@example.com"),
            ))?;
            let mut repos = tx.table_mut::<Repos>();
            repos.insert(repo(REPO, ORG, "r", None))?;
            repos.insert(repo(FORK, ALICE, "r", Some(REPO)))?;
            repos.insert(repo(OTHER, ORG, "other", None))?;
            Ok(())
        })
        .unwrap();
    fx
}

fn fixture() -> Fx {
    fixture_with(&[])
}

fn alice() -> Signature {
    Signature {
        name: "Alice".to_owned(),
        email: "alice@example.com".to_owned(),
        ..Signature::seed()
    }
}

fn write(path: &str, text: &str) -> FileChange {
    FileChange::Write {
        path: path.to_owned(),
        data: text.as_bytes().into(),
        mode: EntryMode::File,
    }
}

fn delete(path: &str) -> FileChange {
    FileChange::Delete {
        path: path.to_owned(),
    }
}

impl Fx {
    fn commit_as(
        &self,
        repo: i64,
        branch: &str,
        changes: &[FileChange],
        message: &str,
        author: &Signature,
    ) -> Result<ObjectId, ApiError> {
        self.store.update(|tx| {
            let parent = self
                .git
                .resolve_ref(tx, repo, &format!("refs/heads/{branch}"))
                .ok();
            Ok(self.git.commit(
                tx, repo, ALICE, branch, parent, changes, message, author, author, false,
            )?)
        })
    }

    fn commit(&self, branch: &str, changes: &[FileChange], message: &str) -> ObjectId {
        self.commit_as(REPO, branch, changes, message, &Signature::seed())
            .unwrap()
    }

    fn branch(&self, repo: i64, name: &str, at: ObjectId) {
        self.store
            .update(|tx| {
                Ok(self
                    .git
                    .update_ref(tx, repo, ALICE, name, None, Some(at), false)?)
            })
            .unwrap();
    }

    fn head(&self, repo: i64, name: &str) -> Result<ObjectId, GitError> {
        self.store
            .view(|tx| Ok(self.git.resolve_ref(tx, repo, name)))
            .unwrap()
    }

    fn commit_object(&self, repo: i64, id: ObjectId) -> Arc<Commit> {
        self.store
            .view(|tx| match self.git.object(tx, repo, id)?.data {
                ObjectData::Commit(c) => Ok(c),
                _ => Err(ApiError::internal("not a commit")),
            })
            .unwrap()
    }

    fn seen(&self) -> Vec<RefChange> {
        self.store
            .view(|tx| Ok(tx.table::<Seen>().0.clone()))
            .unwrap()
    }

    fn update_ref(
        &self,
        name: &str,
        old: Option<ObjectId>,
        new: Option<ObjectId>,
        force: bool,
    ) -> Result<(), ApiError> {
        self.store.update(|tx| {
            Ok(self
                .git
                .update_ref(tx, REPO, ALICE, name, old, new, force)?)
        })
    }
}

fn oid(hex: &str) -> ObjectId {
    hex.parse().unwrap()
}

#[test]
fn object_ids_round_trip_as_lowercase_hex() {
    let text = "0123456789abcdef0123456789ABCDEF01234567";
    let id: ObjectId = text.parse().unwrap();
    assert_eq!(id.to_string(), text.to_ascii_lowercase());
    assert!("0123".parse::<ObjectId>().is_err());
    assert!("g".repeat(40).parse::<ObjectId>().is_err());
}

#[test]
fn objects_hash_to_the_ids_git_gives_them() {
    // Given the SHAs `git hash-object`, `git write-tree` and `git commit-tree` print for the same content
    let fx = fixture();

    // When the same blobs, trees and commits are written
    let first = fx.commit(
        "main",
        &[
            write("c.txt", "c\n"),
            write("a/b.txt", "b\n"),
            FileChange::Write {
                path: "run.sh".to_owned(),
                data: b"#!/bin/sh\n".as_slice().into(),
                mode: EntryMode::Executable,
            },
        ],
        "init\n",
    );
    let second = fx.commit(
        "main",
        &[delete("c.txt"), write("a/b.txt", "B\n")],
        "second\n",
    );

    // Then every ID is git's
    assert_eq!(first, oid("e9af0c6524aed1477408dd8f16ba36e3f7a5856a"));
    assert_eq!(
        fx.commit_object(REPO, first).tree,
        oid("9e993d2018de5c9f3ce713459fcfe1f12891bbd8")
    );
    assert_eq!(second, oid("fbcdb62fab6f4673232f9c63fd8c7af4384232c2"));
    let tree2 = fx.commit_object(REPO, second).tree;
    assert_eq!(tree2, oid("e604897117905cf16ce99110956e7e39cd317b57"));
    fx.store
        .view(|tx| {
            assert_eq!(
                fx.git.write_blob(tx, REPO, b"hello\n")?,
                oid("ce013625030ba8dba906f756967f9e9ca394464a")
            );
            assert_eq!(
                fx.git.write_tree(tx, REPO, &[])?,
                oid("4b825dc642cb6eb9a060e54bf8d69288fbee4904")
            );
            let zoned = Commit {
                tree: tree2,
                parents: Vec::new(),
                author: Signature::seed(),
                committer: Signature {
                    time: Timestamp(1_767_229_200),
                    offset_minutes: 60,
                    ..Signature::seed()
                },
                message: "tz\n".to_owned(),
                gpg_signature: None,
            };
            assert_eq!(
                fx.git.write_commit(tx, REPO, &zoned)?,
                oid("daedf811fe96cb22ae2610906d7f40b1590a2842")
            );
            Ok(())
        })
        .unwrap();
}

fn seed_history(fx: &Fx) -> Vec<(String, ObjectId)> {
    let base = fx.commit("main", &[write("b.md", "b"), write("a.md", "a")], "one\n");
    fx.store
        .update(|tx| {
            let tag = fx.git.write_tag(
                tx,
                REPO,
                &Tag {
                    target: base,
                    target_kind: ObjectKind::Commit,
                    name: "v1.0.0".to_owned(),
                    tagger: Some(Signature::seed()),
                    message: "v1.0.0\n".to_owned(),
                    gpg_signature: None,
                },
            )?;
            fx.git
                .update_ref(tx, REPO, ALICE, "refs/tags/v1.0.0", None, Some(tag), false)?;
            Ok(())
        })
        .unwrap();
    fx.commit("main", &[write("docs/c.md", "c")], "two\n");
    fx.store
        .view(|tx| {
            Ok(fx
                .git
                .refs(tx, REPO, "")
                .into_iter()
                .map(|r| (r.name, r.target))
                .collect())
        })
        .unwrap()
}

#[test]
fn the_same_seed_gives_the_same_shas() {
    // Given two fresh servers
    let (one, two) = (fixture(), fixture());

    // When each applies the same seeded history
    let (refs_one, refs_two) = (seed_history(&one), seed_history(&two));

    // Then every ref and the tag's peeled commit are the same
    assert_eq!(refs_one, refs_two);
    assert_eq!(refs_one.len(), 2);
    let peel = |fx: &Fx| {
        fx.store
            .view(|tx| {
                let tag = fx.git.resolve_ref(tx, REPO, "v1.0.0")?;
                Ok(fx.git.peel_to_commit(tx, REPO, tag)?)
            })
            .unwrap()
    };
    assert_eq!(peel(&one), peel(&two));
}

#[test]
fn an_abbreviated_sha_names_the_commit_it_starts_and_nothing_else() {
    // Given a commit that writes the blob "a"
    let fx = fixture();
    let commit = fx.commit("main", &[write("a.md", "a")], "one\n");
    let hex = commit.to_string();

    // When its prefixes, and other strings, are resolved
    let found = |prefix: &str| {
        fx.store
            .view(|tx| Ok(fx.git.abbreviated_commit(tx, REPO, prefix)))
            .unwrap()
    };

    // Then 7 to 40 lowercase hex digits find the commit, and a blob's prefix, a short or
    // uppercase one find nothing
    assert_eq!(found(&hex[..7]), Some(commit));
    assert_eq!(found(&hex), Some(commit));
    assert_eq!(found(&hex[..6]), None);
    assert_eq!(found(&hex[..7].to_ascii_uppercase()), None);
    assert_eq!(found("2e65efe"), None);
}

#[test]
fn a_commit_of_a_rolled_back_write_has_no_abbreviated_sha() {
    // Given a write that stores a commit and then fails, and one that stores a commit and commits
    let fx = fixture();
    let main = fx.commit("main", &[write("a.md", "a")], "one\n");
    let object = fx.store.view(|tx| Ok(fx.git.object(tx, REPO, main)));
    let ObjectData::Commit(base) = object.unwrap().unwrap().data else {
        panic!("main is not a commit");
    };
    let store = |message: &str, fail: bool| {
        let mut written = None;
        let result = fx.store.update(|tx| {
            let commit = Commit {
                tree: base.tree,
                parents: vec![main],
                author: alice(),
                committer: alice(),
                message: message.to_owned(),
                gpg_signature: None,
            };
            written = Some(fx.git.write_commit(tx, REPO, &commit)?);
            if fail {
                return Err(ApiError::forbidden("refused"));
            }
            Ok(())
        });
        assert_eq!(result.is_ok(), !fail);
        written.unwrap()
    };
    let refused = store("refused\n", true);
    let kept = store("kept\n", false);
    assert_eq!(store("kept\n", true), kept);

    // When each is resolved by its first 7 hex digits, after a failed write stored the kept
    // commit again
    let found = |id: ObjectId| {
        fx.store
            .view(|tx| Ok(fx.git.abbreviated_commit(tx, REPO, &id.to_string()[..7])))
            .unwrap()
    };

    // Then only the committed one resolves, and the refused one is read and refused as a ref
    // target as an ID that was never written
    assert_eq!(found(refused), None);
    assert_eq!(found(kept), Some(kept));
    let read = |id: ObjectId| {
        fx.store
            .view(|tx| Ok(fx.git.object(tx, REPO, id).err()))
            .unwrap()
    };
    let target = |id: ObjectId| {
        fx.store
            .update(|tx| {
                Ok(fx
                    .git
                    .update_ref(tx, REPO, ALICE, "refs/heads/x", None, Some(id), false))
            })
            .unwrap()
    };
    let never = ObjectId([7; 20]);
    assert_eq!(read(refused), read(never));
    assert_eq!(target(refused), target(never));
}

#[test]
fn an_annotated_tag_of_a_rolled_back_write_is_not_kept() {
    // Given a tag that a committed write stored, and a tag of the same commit that a write stored
    // and then failed, also storing the first tag again
    let fx = fixture();
    let main = fx.commit("main", &[write("a.md", "a")], "one\n");
    let tag = |message: &str| Tag {
        target: main,
        target_kind: ObjectKind::Commit,
        name: "v1".to_owned(),
        tagger: Some(alice()),
        message: message.to_owned(),
        gpg_signature: None,
    };
    let kept = fx
        .store
        .update(|tx| Ok(fx.git.write_tag(tx, REPO, &tag("kept\n"))?))
        .unwrap();
    let mut refused = None;
    let result = fx.store.update(|tx| {
        refused = Some(fx.git.write_tag(tx, REPO, &tag("refused\n"))?);
        fx.git.write_tag(tx, REPO, &tag("kept\n"))?;
        Err::<(), _>(ApiError::forbidden("refused"))
    });
    assert!(result.is_err());

    // When both are read by ID
    let read = |id: ObjectId| {
        fx.store
            .view(|tx| Ok(fx.git.object(tx, REPO, id).map(|o| o.data.kind())))
            .unwrap()
    };

    // Then the committed tag stays and the refused one reads as an ID that was never written
    assert_eq!(read(kept), Ok(ObjectKind::Tag));
    assert_eq!(read(refused.unwrap()), read(ObjectId([7; 20])));
}

#[test]
fn a_rolled_back_write_leaves_no_objects_for_a_repository_that_takes_its_id() {
    // Given a write that creates a repository, stores a blob in it and fails
    let fx = fixture();
    let mut blob = None;
    let failed = fx.store.update(|tx| {
        tx.table_mut::<Repos>()
            .insert(repo(13, ORG, "draft", None))?;
        blob = Some(fx.git.write_blob(tx, 13, b"the refused bytes")?);
        Err::<(), _>(ApiError::forbidden("refused"))
    });
    assert!(failed.is_err());

    // When a later write creates a repository with the same ID
    fx.store
        .update(|tx| {
            tx.table_mut::<Repos>()
                .insert(repo(13, ALICE, "next", None))?;
            Ok(())
        })
        .unwrap();

    // Then the new repository does not hold the blob of the failed write
    let read = fx
        .store
        .view(|tx| Ok(fx.git.object(tx, 13, blob.unwrap()).err()))
        .unwrap();
    assert_eq!(read, Some(GitError::NotFound));
}

#[test]
fn a_prefix_that_two_commits_start_names_neither() {
    // Given 17 commits, so that two of them start with the same hex digit
    let fx = fixture();
    let commits: Vec<String> = (0..17)
        .map(|n| {
            fx.commit("main", &[write("n", &n.to_string())], "n\n")
                .to_string()
        })
        .collect();
    let shared = commits
        .iter()
        .find(|c| commits.iter().filter(|o| o[..1] == c[..1]).count() > 1)
        .unwrap();

    // When the object store resolves that digit and each full ID
    let odb = fx.store.view(|tx| Ok(fx.git.odb(tx, REPO))).unwrap();

    // Then the digit names no commit and each full ID names its own
    assert_eq!(odb.unique_commit(&shared[..1]), None);
    for commit in &commits {
        assert_eq!(
            odb.unique_commit(commit).map(|id| id.to_string()),
            Some(commit.clone())
        );
    }
}

#[test]
fn a_fork_that_leaves_its_network_resolves_the_shas_it_left_with_and_not_later_ones() {
    // Given a commit in a private network whose root is then made public by a write that first
    // stores another commit, so its private fork leaves with a copy of the objects
    let fx = fixture();
    let before = fx.commit("main", &[write("a.md", "a")], "one\n");
    let object = fx.store.view(|tx| Ok(fx.git.object(tx, REPO, before)));
    let ObjectData::Commit(base) = object.unwrap().unwrap().data else {
        panic!("main is not a commit");
    };
    let during = fx
        .store
        .update(|tx| {
            let during = Commit {
                parents: vec![before],
                message: "during\n".to_owned(),
                ..Commit::clone(&base)
            };
            let during = fx.git.write_commit(tx, REPO, &during)?;
            let mut root = Repo::clone(tx.table::<Repos>().get(REPO).unwrap());
            root.visibility = Visibility::Public;
            tx.table_mut::<Repos>().replace(root)?;
            fx.git.split_network(tx, REPO)?;
            Ok(during)
        })
        .unwrap();

    // When the root writes a commit after the split
    let after = fx.commit("main", &[write("b.md", "b")], "two\n");
    let found = |repo: i64, id: ObjectId| {
        fx.store
            .view(|tx| Ok(fx.git.abbreviated_commit(tx, repo, &id.to_string()[..7])))
            .unwrap()
    };

    // Then the fork resolves the commits from before and during the split and not the later one
    assert_eq!(found(FORK, before), Some(before));
    assert_eq!(found(FORK, during), Some(during));
    assert_eq!(found(FORK, after), None);
    assert_eq!(found(REPO, after), Some(after));
}

#[test]
fn update_ref_checks_the_expected_value_and_fast_forwards() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a", "1")], "1");
    let c2 = fx.commit("main", &[write("a", "2")], "2");

    // Given a branch at c2, when it is created again, moved from a stale value or rewound
    fx.update_ref("refs/heads/topic", None, Some(c1), false)
        .unwrap();
    let exists = fx.update_ref("refs/heads/topic", None, Some(c2), false);
    let stale = fx.update_ref("refs/heads/topic", Some(c2), Some(c1), false);
    let rewind = fx.update_ref("refs/heads/main", Some(c2), Some(c1), false);

    // Then each is refused with GitHub's status and the refs stay
    assert_eq!(exists.unwrap_err().status, 422);
    assert_eq!(stale.unwrap_err().status, 422);
    assert_eq!(rewind.unwrap_err().status, 422);
    assert_eq!(fx.head(REPO, "refs/heads/main"), Ok(c2));
    assert_eq!(fx.head(REPO, "refs/heads/topic"), Ok(c1));

    // When forced, a fast-forward and a delete go through
    fx.update_ref("refs/heads/main", Some(c2), Some(c1), true)
        .unwrap();
    fx.update_ref("refs/heads/topic", Some(c1), Some(c2), false)
        .unwrap();
    fx.update_ref("refs/heads/topic", Some(c2), None, false)
        .unwrap();

    // Then the subscriber saw each change with its forced flag
    let seen = fx.seen();
    let last: Vec<_> = seen.iter().rev().take(3).rev().cloned().collect();
    assert_eq!(
        last,
        vec![
            RefChange {
                repo_id: REPO,
                sender: ALICE,
                name: "refs/heads/main".to_owned(),
                old: Some(c2),
                new: Some(c1),
                forced: true,
            },
            RefChange {
                repo_id: REPO,
                sender: ALICE,
                name: "refs/heads/topic".to_owned(),
                old: Some(c1),
                new: Some(c2),
                forced: false,
            },
            RefChange {
                repo_id: REPO,
                sender: ALICE,
                name: "refs/heads/topic".to_owned(),
                old: Some(c2),
                new: None,
                forced: false,
            },
        ]
    );
    assert_eq!(fx.head(REPO, "refs/heads/topic"), Err(GitError::NotFound));
}

#[test]
fn update_ref_refuses_bad_names_and_targets() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a", "1")], "1");
    let errors = |name: &str, new: Option<ObjectId>| {
        fx.store
            .update(|tx| Ok(fx.git.update_ref(tx, REPO, ALICE, name, None, new, false)))
            .unwrap()
            .unwrap_err()
    };
    for name in [
        "main",
        "refs/",
        "refs/heads/a..b",
        "refs/heads/a b",
        "refs/heads/x.lock",
        "refs/tags/v1.lock/rc",
        "refs/heads/.x",
        "refs/heads//x",
    ] {
        assert!(
            matches!(errors(name, Some(c1)), GitError::Invalid(_)),
            "{name}"
        );
    }
    let longest = format!("refs/heads/{}", "a".repeat(244));
    assert!(matches!(
        errors(&format!("{longest}a"), Some(c1)),
        GitError::Invalid(_)
    ));
    fx.update_ref(&longest, None, Some(c1), false).unwrap();
    let blob = fx
        .store
        .view(|tx| Ok(fx.git.write_blob(tx, REPO, b"x")?))
        .unwrap();
    assert_eq!(errors("refs/heads/blob", Some(blob)), GitError::WrongKind);
    assert_eq!(
        errors("refs/heads/none", Some(ObjectId([7; 20]))),
        GitError::NotFound
    );
    assert_eq!(errors("refs/heads/none", None), GitError::NotFound);
    let before = fx.seen().len();
    fx.update_ref("refs/heads/main", Some(c1), Some(c1), false)
        .unwrap();
    assert_eq!(fx.seen().len(), before);
}

#[test]
fn a_refused_or_failed_update_leaves_the_refs_as_they_were() {
    let fx = fixture_with(&[refuse_blocked]);
    let c1 = fx.commit("main", &[write("a", "1")], "1");

    // When a subscriber refuses one update, and another update fails after moving a ref
    let refused = fx.update_ref("refs/heads/blocked", None, Some(c1), false);
    let failed: Result<(), ApiError> = fx.store.update(|tx| {
        fx.git
            .update_ref(tx, REPO, ALICE, "refs/heads/later", None, Some(c1), false)?;
        Err(ApiError::internal("later step failed"))
    });

    // Then the subscriber's error comes back and neither ref exists
    assert_eq!(refused.unwrap_err().status, 403);
    assert!(failed.is_err());
    assert_eq!(fx.head(REPO, "refs/heads/blocked"), Err(GitError::NotFound));
    assert_eq!(fx.head(REPO, "refs/heads/later"), Err(GitError::NotFound));
    assert_eq!(fx.seen().len(), 1);
}

#[test]
fn reset_brings_the_seeded_refs_back() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a", "1")], "1");
    let snapshot = fx.store.snapshot();
    fx.commit("main", &[write("a", "2")], "2");
    fx.update_ref("refs/heads/extra", None, Some(c1), false)
        .unwrap();

    fx.store.restore(&snapshot);

    assert_eq!(fx.head(REPO, "main"), Ok(c1));
    assert_eq!(fx.head(REPO, "extra"), Err(GitError::NotFound));
}

#[test]
fn deleting_the_last_repository_of_a_network_drops_its_objects_unless_it_rolls_back() {
    // Given a repository with no forks and a commit
    let fx = fixture();
    let pushed = fx
        .commit_as(OTHER, "main", &[write("a", "1")], "1", &Signature::seed())
        .unwrap();
    let other = fx
        .store
        .view(|tx| Ok(tx.table::<Repos>().get(OTHER).cloned()))
        .unwrap()
        .unwrap();
    let held = |fx: &Fx| {
        fx.store
            .view(|tx| Ok(tx.table::<Networks>().0.read().contains_key(&OTHER)))
            .unwrap()
    };

    // When its deletion rolls back, and then a deletion commits
    let failed: Result<(), ApiError> = fx.store.update(|tx| {
        tx.delete(&Deleted::Repo(other.clone()))?;
        Err(ApiError::internal("later step failed"))
    });
    let read = fx
        .store
        .view(|tx| Ok(fx.git.object(tx, OTHER, pushed).is_ok()))
        .unwrap();
    let kept = held(&fx);
    fx.store
        .update(|tx| tx.delete(&Deleted::Repo(other.clone())))
        .unwrap();

    // Then the rolled-back deletion keeps the objects, and the committed one lets them go
    assert!(failed.is_err());
    assert!(read);
    assert!(kept);
    assert!(!held(&fx));
}

#[test]
fn reset_forgets_the_objects_written_after_the_snapshot() {
    // Given a seeded commit, and a commit written after the snapshot
    let fx = fixture();
    let seeded = fx.commit("main", &[write("a", "1")], "1");
    let snapshot = fx.store.snapshot();
    let later = fx.commit("main", &[write("a", "2")], "2");

    // When the store is reset, and reset again after another write
    fx.store.restore(&snapshot);
    let again = fx.commit("main", &[write("a", "3")], "3");
    fx.store.restore(&snapshot);

    // Then only the seeded commit is read and resolved by its first 7 hex digits
    let found = |id: ObjectId| {
        fx.store
            .view(|tx| {
                Ok((
                    fx.git.object(tx, REPO, id).is_ok(),
                    fx.git.abbreviated_commit(tx, REPO, &id.to_string()[..7]),
                ))
            })
            .unwrap()
    };
    assert_eq!(found(seeded), (true, Some(seeded)));
    assert_eq!(found(later), (false, None));
    assert_eq!(found(again), (false, None));
}

#[test]
fn refs_resolve_short_names_and_list_by_prefix() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a", "1")], "1");
    fx.branch(REPO, "refs/heads/prompts/b", c1);
    fx.branch(REPO, "refs/heads/prompts/a", c1);
    fx.branch(REPO, "refs/heads/promptsx", c1);
    fx.branch(REPO, "refs/tags/main", c1);

    fx.store
        .view(|tx| {
            let names = |prefix: &str| -> Vec<String> {
                fx.git
                    .refs(tx, REPO, prefix)
                    .into_iter()
                    .map(|r| r.name)
                    .collect()
            };
            assert_eq!(
                names("refs/heads/prompts/"),
                ["refs/heads/prompts/a", "refs/heads/prompts/b"]
            );
            assert_eq!(names("tags/"), ["refs/tags/main"]);
            assert_eq!(names("refs/heads/none/"), Vec::<String>::new());
            assert_eq!(fx.git.refs(tx, OTHER, ""), []);
            assert_eq!(fx.git.resolve_ref(tx, REPO, "HEAD"), Ok(c1));
            assert_eq!(fx.git.resolve_ref(tx, REPO, "heads/prompts/a"), Ok(c1));
            assert_eq!(fx.git.resolve_ref(tx, REPO, "prompts/a"), Ok(c1));
            assert_eq!(
                fx.git.resolve_ref(tx, REPO, "nope"),
                Err(GitError::NotFound)
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn commits_refuse_bad_paths_and_a_stale_parent() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("c.txt", "c"), write("d/e.txt", "e")], "1");
    for change in [
        write("../x", "x"),
        write("a//b", "x"),
        write("", "x"),
        write(".git/config", "x"),
        write("c.txt/x", "x"),
        write("d", "x"),
        delete("missing.txt"),
        delete("missing/x"),
        delete("d"),
    ] {
        let result = fx.commit_as(
            REPO,
            "main",
            std::slice::from_ref(&change),
            "x",
            &Signature::seed(),
        );
        assert_eq!(result.unwrap_err().status, 422, "{change:?}");
    }
    let stale = fx.store.update(|tx| {
        Ok(fx.git.commit(
            tx,
            REPO,
            ALICE,
            "main",
            None,
            &[write("x", "x")],
            "x",
            &Signature::seed(),
            &Signature::seed(),
            false,
        )?)
    });
    assert_eq!(stale.unwrap_err().status, 422);
    assert_eq!(fx.head(REPO, "main"), Ok(c1));
}

#[test]
fn expressions_name_blobs_trees_commits_and_tags() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("docs/a.md", "a\n")], "1");
    let tag = fx
        .store
        .update(|tx| {
            let tag = fx.git.write_tag(
                tx,
                REPO,
                &Tag {
                    target: c1,
                    target_kind: ObjectKind::Commit,
                    name: "v1".to_owned(),
                    tagger: None,
                    message: String::new(),
                    gpg_signature: None,
                },
            )?;
            fx.git
                .update_ref(tx, REPO, ALICE, "refs/tags/v1", None, Some(tag), false)?;
            Ok(tag)
        })
        .unwrap();
    let tree = fx.commit_object(REPO, c1).tree;
    fx.store
        .view(|tx| {
            let eval = |e: &str| fx.git.expression(tx, REPO, e);
            assert!(matches!(&eval("main:docs/a.md")?.data, ObjectData::Blob(b) if &**b == b"a\n"));
            assert!(matches!(
                &eval(&format!("{c1}:docs/a.md"))?.data,
                ObjectData::Blob(_)
            ));
            assert_eq!(eval("HEAD:")?.id, tree);
            assert_eq!(eval("v1:")?.id, tree);
            assert!(matches!(eval("main:docs")?.data, ObjectData::Tree(_)));
            assert_eq!(eval("main")?.id, c1);
            assert_eq!(eval(&c1.to_string())?.id, c1);
            assert_eq!(eval("v1")?.id, tag);
            assert!(matches!(eval("v1")?.data, ObjectData::Tag(_)));
            for missing in ["main:docs/b.md", "main:docs/a.md/x", "nope:", "nope", ""] {
                assert_eq!(eval(missing), Err(GitError::NotFound), "{missing}");
            }
            Ok(())
        })
        .unwrap();
}

fn divergent(fx: &Fx) -> (ObjectId, ObjectId, ObjectId) {
    let base = fx.commit(
        "main",
        &[
            write("a.txt", "1\n"),
            write("b.txt", "1\n"),
            write("c.txt", "same\n"),
        ],
        "base",
    );
    fx.branch(REPO, "refs/heads/feature", base);
    let main = fx.commit("main", &[write("a.txt", "2\n")], "main change");
    fx.commit("feature", &[write("b.txt", "2\n")], "feature one");
    let feature = fx.commit(
        "feature",
        &[
            delete("c.txt"),
            write("e.txt", "same\n"),
            write("d.txt", "d\n"),
        ],
        "feature two",
    );
    (base, main, feature)
}

#[test]
fn exclusive_commits_are_the_commits_only_the_tip_reaches() {
    // Given divergent branches whose commits all share one time, and a history whose
    // commits each claim an older time than their parent
    let fx = fixture();
    let (base, main, feature) = divergent(&fx);
    let one = fx.commit_object(REPO, feature).parents[0];
    fx.branch(REPO, "refs/heads/dated", main);
    let at = |n: i64| Signature {
        time: Timestamp(Timestamp::SEED.0 - n),
        ..alice()
    };
    let dated: Vec<ObjectId> = (1..=3)
        .map(|n| {
            fx.commit_as(
                REPO,
                "dated",
                &[write("n.txt", &n.to_string())],
                "dated",
                &at(n),
            )
            .unwrap()
        })
        .collect();
    let walk = |tip: ObjectId, others: &[ObjectId]| -> Vec<ObjectId> {
        fx.store
            .view(|tx| Ok(fx.git.exclusive_commits(tx, REPO, tip, others)?))
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };
    let sorted = |mut ids: Vec<ObjectId>| {
        ids.sort_unstable();
        ids
    };
    // When
    let walks = [
        sorted(walk(feature, &[main])),
        walk(main, &[feature]),
        walk(feature, &[feature]),
        walk(feature, &[main, one]),
        sorted(walk(feature, &[])),
        walk(dated[2], &[main]),
        walk(dated[2], &[dated[0], feature]),
    ];
    // Then each walk gives what git rev-list gives, children before their parents
    assert_eq!(
        walks,
        [
            sorted(vec![feature, one]),
            vec![main],
            vec![],
            vec![feature],
            sorted(vec![feature, one, base]),
            vec![dated[2], dated[1], dated[0]],
            vec![dated[2], dated[1]],
        ]
    );
}

#[test]
fn the_newest_commits_outside_a_history_are_the_first_of_the_whole_walk() {
    // Given topic two commits past feature, a merge of base into topic that reaches base sooner
    // than main does, one more commit, and side five commits past main
    let fx = fixture();
    let (base, main, feature) = divergent(&fx);
    fx.branch(REPO, "refs/heads/topic", feature);
    fx.commit("topic", &[write("t.txt", "1\n")], "topic one");
    let two = fx.commit("topic", &[write("t.txt", "2\n")], "topic two");
    let tree = fx.commit_object(REPO, two).tree;
    let merge = fx
        .store
        .update(|tx| {
            let commit = Commit {
                tree,
                parents: vec![two, base],
                author: alice(),
                committer: alice(),
                message: "merge\n".to_owned(),
                gpg_signature: None,
            };
            Ok(fx.git.write_commit(tx, REPO, &commit)?)
        })
        .unwrap();
    fx.branch(REPO, "refs/heads/merged", merge);
    let top = fx.commit("merged", &[write("t.txt", "3\n")], "topic three");
    fx.branch(REPO, "refs/heads/side", main);
    let mut side = main;
    for n in 1..=5 {
        side = fx.commit("side", &[write("s.txt", &n.to_string())], "side");
    }
    let walks = [(top, main), (top, side), (side, top), (feature, top)];
    let mut histories = std::collections::HashMap::new();
    for (tip, other) in walks {
        // When
        let (whole, outside) = fx
            .store
            .view(|tx| {
                let whole = fx.git.exclusive_commits(tx, REPO, tip, &[other])?;
                let history = histories
                    .entry(other)
                    .or_insert_with(|| Ancestry::new(REPO, other));
                let outside: Vec<Vec<ObjectId>> = (0..=whole.len() + 1)
                    .map(|limit| history.newest_outside(tx, &fx.git, tip, limit))
                    .collect::<Result<_, _>>()?;
                Ok((whole, outside))
            })
            .unwrap();
        // Then each limit gives the first commits of the whole walk, also from a history of
        // the other commit that earlier walks read
        let whole: Vec<ObjectId> = whole.into_iter().map(|(id, _)| id).collect();
        for (limit, first) in outside.into_iter().enumerate() {
            assert_eq!(
                first,
                whole[..limit.min(whole.len())],
                "{tip} {other} {limit}"
            );
        }
    }
}

#[test]
fn histories_are_shared_through_any_common_ancestor_and_reached_through_any_target() {
    // Given divergent branches, two orphan commits with no parent, a merge of the first orphan
    // and feature, a merge of the two orphans, a commit after a merge of feature with more
    // orphans than the roots that a commit keeps, two branches from that commit, and a commit
    // after a merge of as many other orphans
    let fx = fixture();
    let (base, main, feature) = divergent(&fx);
    let one = fx.commit_object(REPO, feature).parents[0];
    let tree = fx.commit_object(REPO, main).tree;
    let write = |parents: Vec<ObjectId>, message: &str| {
        fx.store
            .update(|tx| {
                let commit = Commit {
                    tree,
                    parents: parents.clone(),
                    author: alice(),
                    committer: alice(),
                    message: message.to_owned(),
                    gpg_signature: None,
                };
                Ok(fx.git.write_commit(tx, REPO, &commit)?)
            })
            .unwrap()
    };
    let orphan = write(vec![], "orphan\n");
    let other = write(vec![], "other orphan\n");
    let joined = write(vec![orphan, feature], "join\n");
    let orphans = write(vec![other, orphan], "join the orphans\n");
    let mut crowd: Vec<ObjectId> = (0..crate::odb::MAX_ROOTS)
        .map(|n| write(vec![], &format!("crowd {n}\n")))
        .collect();
    let member = crowd[0];
    crowd.push(feature);
    let after = write(vec![write(crowd, "join the crowd\n")], "after the crowd\n");
    let left = write(vec![after], "left of the crowd\n");
    let right = write(vec![after], "right of the crowd\n");
    let apart = (0..=crate::odb::MAX_ROOTS)
        .map(|n| write(vec![], &format!("apart {n}\n")))
        .collect();
    let apart = write(vec![write(apart, "join apart\n")], "after apart\n");
    // When
    let (shared, reached, history) = fx
        .store
        .view(|tx| {
            let mut history = Ancestry::new(REPO, after);
            let history = [
                history.contains(tx, &fx.git, after)?,
                history.contains(tx, &fx.git, feature)?,
                history.contains(tx, &fx.git, main)?,
                history.contains(tx, &fx.git, base)?,
                history.contains(tx, &fx.git, member)?,
                history.contains(tx, &fx.git, orphan)?,
                history.shares_history(tx, &fx.git, right)?,
                history.shares_history(tx, &fx.git, main)?,
                history.shares_history(tx, &fx.git, apart)?,
                history.shares_history(tx, &fx.git, orphan)?,
            ];
            let shares = |a, b| Ancestry::new(REPO, b).shares_history(tx, &fx.git, a);
            let reaches = |from, targets: &[ObjectId]| {
                fx.git
                    .reaches_any(tx, REPO, from, &targets.iter().copied().collect())
            };
            Ok((
                [
                    shares(main, feature)?,
                    shares(orphan, main)?,
                    shares(joined, main)?,
                    shares(joined, orphan)?,
                    shares(orphans, main)?,
                    shares(orphans, joined)?,
                    shares(other, joined)?,
                    shares(after, main)?,
                    shares(member, after)?,
                    shares(after, orphan)?,
                    shares(left, right)?,
                    shares(apart, left)?,
                ],
                [
                    reaches(feature, &[main, one])?,
                    reaches(main, &[feature, one])?,
                    reaches(base, &[base])?,
                    reaches(joined, &[main, base])?,
                    reaches(main, &[])?,
                ],
                history,
            ))
        })
        .unwrap();
    // Then two commits share history when git merge-base finds a common ancestor, and a walk
    // reaches a target when one is in the history, as git merge-base --is-ancestor answers,
    // also when one history answers questions out of generation order
    assert_eq!(
        shared,
        [
            true, false, true, true, false, true, false, true, true, false, true, false
        ]
    );
    assert_eq!(reached, [true, false, true, true, false]);
    assert_eq!(
        history,
        [
            true, true, false, true, true, false, true, true, false, false
        ]
    );
}

#[test]
fn ancestry_follows_each_parent_of_a_merge_and_no_other_branch() {
    // Given divergent branches and a merge of feature, the longer branch, into main
    let fx = fixture();
    let (base, main, feature) = divergent(&fx);
    let one = fx.commit_object(REPO, feature).parents[0];
    let tree = fx.commit_object(REPO, main).tree;
    let merge = fx
        .store
        .update(|tx| {
            let commit = Commit {
                tree,
                parents: vec![main, feature],
                author: alice(),
                committer: alice(),
                message: "merge\n".to_owned(),
                gpg_signature: None,
            };
            Ok(fx.git.write_commit(tx, REPO, &commit)?)
        })
        .unwrap();
    // When
    let ancestry = |ancestor: ObjectId, of: ObjectId| {
        fx.store
            .view(|tx| Ok(fx.git.is_ancestor(tx, REPO, ancestor, of)?))
            .unwrap()
    };
    // Then every commit is in the history of the merge and no tip is in the history of the
    // other branch, as git merge-base --is-ancestor answers
    assert_eq!(
        [
            ancestry(one, merge),
            ancestry(base, merge),
            ancestry(main, merge),
            ancestry(merge, merge),
            ancestry(main, feature),
            ancestry(feature, main),
            ancestry(one, main),
            ancestry(merge, feature),
        ],
        [true, true, true, true, false, false, false, false]
    );
}

#[test]
fn an_ancestry_of_a_tip_that_names_no_commit_answers_no_question() {
    // Given the tree of main and an object ID that names no object
    let fx = fixture();
    let (_, main, _) = divergent(&fx);
    let tree = fx.commit_object(REPO, main).tree;
    let missing = ObjectId([7; 20]);
    for (tip, error) in [(tree, GitError::WrongKind), (missing, GitError::NotFound)] {
        // When the history of each is asked about the tip itself
        let answers = fx
            .store
            .view(|tx| {
                Ok((
                    Ancestry::new(REPO, tip).contains(tx, &fx.git, tip),
                    Ancestry::new(REPO, tip).shares_history(tx, &fx.git, tip),
                    Ancestry::new(REPO, tip).newest_outside(tx, &fx.git, tip, 1),
                    Ancestry::new(REPO, tip).newest_outside(tx, &fx.git, main, 0),
                ))
            })
            .unwrap();

        // Then each question fails, as no commit has that history, also one that asks for no
        // commits
        assert_eq!(
            answers,
            (
                Err(error.clone()),
                Err(error.clone()),
                Err(error.clone()),
                Err(error.clone())
            ),
            "{tip}"
        );
    }
}

#[test]
fn a_walk_from_a_head_that_names_no_commit_fails_at_any_limit() {
    // Given the tree of main and an object ID that names no object
    let fx = fixture();
    let (_, main, _) = divergent(&fx);
    let tree = fx.commit_object(REPO, main).tree;
    let missing = ObjectId([7; 20]);
    for (head, error) in [(tree, GitError::WrongKind), (missing, GitError::NotFound)] {
        // When the commits of each that main does not reach are asked for, also none of them
        let answers = fx
            .store
            .view(|tx| {
                Ok([0, 1].map(|limit| {
                    Ancestry::new(REPO, main).newest_outside(tx, &fx.git, head, limit)
                }))
            })
            .unwrap();

        // Then each limit fails the same way, as the walk has no commit to start from
        assert_eq!(answers, [Err(error.clone()), Err(error.clone())], "{head}");
    }
}

type FileRow<'a> = (
    &'a str,
    FileStatus,
    Option<&'a str>,
    u64,
    u64,
    Option<&'a str>,
);

#[test]
fn compare_counts_divergent_branches_from_their_merge_base() {
    let fx = fixture();
    let (base, main, feature) = divergent(&fx);

    let (cmp, merge_base) = fx
        .store
        .view(|tx| {
            Ok((
                fx.git.compare(tx, REPO, main, feature)?,
                fx.git.merge_base(tx, REPO, main, feature)?,
            ))
        })
        .unwrap();

    assert_eq!(cmp.merge_base, Some(base));
    assert_eq!(merge_base, Some(base));
    assert_eq!((cmp.ahead_by, cmp.behind_by), (2, 1));
    let messages: Vec<&str> = cmp
        .commits
        .iter()
        .map(|(_, c)| c.message.as_str())
        .collect();
    assert_eq!(messages, ["feature one", "feature two"]);
    assert_eq!(cmp.commits[1].0, feature);
    let files: Vec<FileRow<'_>> = cmp
        .files
        .iter()
        .map(|f| {
            (
                f.path.as_str(),
                f.status,
                f.previous_path.as_deref(),
                f.additions,
                f.deletions,
                f.patch.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        files,
        [
            (
                "b.txt",
                FileStatus::Modified,
                None,
                1,
                1,
                Some("@@ -1 +1 @@\n-1\n+2")
            ),
            (
                "d.txt",
                FileStatus::Added,
                None,
                1,
                0,
                Some("@@ -0,0 +1 @@\n+d")
            ),
            ("e.txt", FileStatus::Renamed, Some("c.txt"), 0, 0, None),
        ]
    );
}

#[test]
fn patches_match_git_diff_hunks_and_missing_newlines() {
    // Given the hunks `git diff -U3` prints for the same two versions
    let before: String = (1..=20).map(|n| n.to_string() + "\n").collect();
    let after = before
        .replace("\n2\n", "\ntwo\n")
        .replace("\n8\n", "\neight\n")
        .replace("\n19\n", "\nnineteen\n");
    let expected = "@@ -1,11 +1,11 @@\n 1\n-2\n+two\n 3\n 4\n 5\n 6\n 7\n-8\n+eight\n 9\n 10\n 11\n\
                    @@ -16,5 +16,5 @@\n 16\n 17\n 18\n-19\n+nineteen\n 20";

    // Then the patch text and counts are git's
    assert_eq!(
        crate::diff::text_patch(&before, &after),
        (Some(expected.to_owned()), 3, 3)
    );
    assert_eq!(
        crate::diff::text_patch("x\ny", "x\nz\n"),
        (
            Some("@@ -1,2 +1,2 @@\n x\n-y\n\\ No newline at end of file\n+z".to_owned()),
            1,
            1
        )
    );
}

#[test]
fn compare_gives_binary_files_no_patch() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("text.txt", "x\n")], "1");
    let c2 = fx.commit(
        "main",
        &[FileChange::Write {
            path: "bin.dat".to_owned(),
            data: b"\x00\x01\x02".as_slice().into(),
            mode: EntryMode::File,
        }],
        "2",
    );
    let cmp = fx
        .store
        .view(|tx| Ok(fx.git.compare(tx, REPO, c1, c2)?))
        .unwrap();
    assert_eq!((cmp.ahead_by, cmp.behind_by), (1, 0));
    assert_eq!(cmp.files.len(), 1);
    assert_eq!(cmp.files[0].status, FileStatus::Added);
    assert_eq!(cmp.files[0].patch, None);
}

#[test]
fn compare_takes_a_same_named_rename_source_only_among_the_first_100_as_git_does() {
    for (others, source) in [(99, "e/x"), (100, "d/f001")] {
        // Given identical files in d and e/x, then a commit that replaces them all with z/x
        let fx = fixture();
        let names: Vec<String> = (1..=others).map(|i| format!("d/f{i:03}")).collect();
        let mut base: Vec<FileChange> = names.iter().map(|n| write(n, "same\n")).collect();
        base.push(write("e/x", "same\n"));
        let start = fx.commit("main", &base, "base");
        let mut moved: Vec<FileChange> = names.iter().map(|n| delete(n)).collect();
        moved.extend([delete("e/x"), write("z/x", "same\n")]);
        let next = fx.commit("main", &moved, "move");

        // When
        let cmp = fx
            .store
            .view(|tx| Ok(fx.git.compare(tx, REPO, start, next)?))
            .unwrap();

        // Then z/x renames the source that git 2.56 picks
        let renamed: Vec<_> = cmp
            .files
            .iter()
            .filter(|f| f.status == FileStatus::Renamed)
            .map(|f| (f.path.as_str(), f.previous_path.as_deref()))
            .collect();
        assert_eq!(renamed, [("z/x", Some(source))], "{others}");
    }
}

#[test]
fn merge_joins_divergent_branches_with_a_signed_web_flow_commit() {
    let fx = fixture();
    let (_, main, feature) = divergent(&fx);

    let merged = fx
        .store
        .update(|tx| {
            Ok(fx
                .git
                .merge(tx, REPO, ALICE, "main", "feature", "Merge feature")?)
        })
        .unwrap();

    assert_eq!(fx.head(REPO, "refs/heads/main"), Ok(merged.commit));
    let commit = fx.commit_object(REPO, merged.commit);
    assert_eq!(commit.parents, [main, feature]);
    assert_eq!(commit.message, "Merge feature");
    assert_eq!(
        commit.author,
        Signature {
            name: "alice".to_owned(),
            email: "alice@example.com".to_owned(),
            time: MERGE_TIME,
            offset_minutes: 0,
        }
    );
    assert_eq!(commit.committer, Signature::web_flow(MERGE_TIME));
    assert_eq!(fx.git.verification(&commit), SignatureState::Valid);
    fx.store
        .view(|tx| {
            let text = |path: &str| match fx.git.expression(tx, REPO, &format!("main:{path}")) {
                Ok(o) => match o.data {
                    ObjectData::Blob(b) => Some(String::from_utf8_lossy(&b).into_owned()),
                    _ => None,
                },
                Err(_) => None,
            };
            assert_eq!(text("a.txt").as_deref(), Some("2\n"));
            assert_eq!(text("b.txt").as_deref(), Some("2\n"));
            assert_eq!(text("c.txt"), None);
            assert_eq!(text("d.txt").as_deref(), Some("d\n"));
            assert_eq!(text("e.txt").as_deref(), Some("same\n"));
            Ok(())
        })
        .unwrap();
    let last = fx.seen().pop().unwrap();
    assert_eq!(
        (last.sender, last.old, last.new, last.forced),
        (ALICE, Some(main), Some(merged.commit), false)
    );

    let again = fx.store.update(|tx| {
        Ok(fx
            .git
            .merge(tx, REPO, ALICE, "main", &feature.to_string(), "again")?)
    });
    assert_eq!(again.unwrap_err(), ApiError::from(GitError::NothingToMerge));
}

#[test]
fn merge_combines_new_files_in_the_same_directory() {
    let fx = fixture();
    let base = fx.commit("main", &[write("dir/keep", "k")], "base");
    fx.branch(REPO, "refs/heads/feature", base);
    fx.commit("main", &[write("dir/x", "x")], "x");
    fx.commit("feature", &[write("dir/y", "y")], "y");
    let bob = 3;

    let merged = fx
        .store
        .update(|tx| {
            tx.table_mut::<Accounts>()
                .insert(account(bob, "bob", AccountKind::User, None))?;
            Ok(fx.git.merge(tx, REPO, bob, "main", "feature", "m")?)
        })
        .unwrap();

    assert_eq!(
        fx.commit_object(REPO, merged.commit).author.email,
        "3+bob@users.noreply.github.com"
    );
    let names = fx
        .store
        .view(|tx| match fx.git.expression(tx, REPO, "main:dir")?.data {
            ObjectData::Tree(t) => Ok(t.iter().map(|e| e.name.clone()).collect::<Vec<_>>()),
            _ => Ok(Vec::new()),
        })
        .unwrap();
    assert_eq!(names, ["keep", "x", "y"]);
}

#[test]
fn merge_reports_a_conflict_and_changes_nothing() {
    let fx = fixture();
    let base = fx.commit(
        "main",
        &[write("a.txt", "1\n"), write("b.txt", "1\n")],
        "base",
    );
    fx.branch(REPO, "refs/heads/feature", base);
    fx.commit("main", &[write("a.txt", "main\n")], "main");
    let feature = fx.commit(
        "feature",
        &[write("a.txt", "feature\n"), delete("b.txt")],
        "feature",
    );
    let main = fx.commit("main", &[write("b.txt", "changed\n")], "main again");

    let result =
        fx.store.update(
            |tx| match fx.git.merge(tx, REPO, ALICE, "main", "feature", "m") {
                Err(GitError::Conflict { paths }) => Ok(paths),
                other => Err(ApiError::internal(format!("{other:?}"))),
            },
        );

    assert_eq!(result.unwrap(), ["a.txt", "b.txt"]);
    assert_eq!(fx.head(REPO, "main"), Ok(main));
    let mergeable = fx
        .store
        .view(|tx| {
            Ok((
                fx.git.mergeable(tx, REPO, main, feature)?,
                fx.git.mergeable(tx, REPO, main, base)?,
            ))
        })
        .unwrap();
    assert_eq!(mergeable, (false, true));
}

#[test]
fn merged_tree_joins_changes_apart_and_refuses_changes_that_meet_as_git_merge_file_does() {
    let abcd = "a\nb\nc\nd\n";
    let xyyz = "x\ny\ny\nz\n";
    let indented = "a\nx\nx\n    y\nz\n";
    for (origin, ours, theirs, merged) in [
        (abcd, "A\nb\nc\nd\n", "a\nb\nc\nD\n", Some("A\nb\nc\nD\n")),
        (abcd, "A\nb\nc\nd\n", "A\nb\nc\nd\nE", Some("A\nb\nc\nd\nE")),
        (abcd, "A\nb\nc\nd\n", "A\nb\nc\nD\n", Some("A\nb\nc\nD\n")),
        (abcd, "A\nb\nc\nd\n", "X\nb\nc\nd\n", None),
        (abcd, "a\nx\nb\nc\nd\n", "a\ny\nb\nc\nd\n", None),
        (abcd, "a\nB\nc\nd\n", "a\nb\nC\nd\n", None),
        (abcd, "a\nb\nX\nc\nd\n", "a\nb\nC\nd\n", None),
        (abcd, "A\nB\nc\nd\n", "A\nb\nc\nd\n", None),
        (xyyz, "x\ny\nz\n", "X\ny\ny\nz\n", Some("X\ny\nz\n")),
        (xyyz, "x\ny\nz\n", "x\ny\ny\nZ\n", None),
        (indented, "a\nx\n    y\nz\n", "a\nx\nx\n    Y\nz\n", None),
        (
            indented,
            "a\nx\n    y\nz\n",
            "A\nx\nx\n    y\nz\n",
            Some("A\nx\n    y\nz\n"),
        ),
        (
            "\n\n    y\na\na\n",
            "\n    y\na\na\n",
            "\n\n    y\n    y\na\na\n",
            Some("\n    y\n    y\na\na\n"),
        ),
        (
            "a\n\nx\nx\n    y\n    y\n    y\n",
            "a\n\nx\nx\nx\n    y\n    y\n    y\n",
            "a\nx\nx\n    y\n    y\n    y\n",
            Some("a\nx\nx\nx\n    y\n    y\n    y\n"),
        ),
    ] {
        // Given x.txt changed on main and on feature from one base
        let fx = fixture();
        let base = fx.commit("main", &[write("x.txt", origin)], "base");
        fx.branch(REPO, "refs/heads/feature", base);
        fx.branch(REPO, "refs/heads/want", base);
        let main = fx.commit("main", &[write("x.txt", ours)], "ours");
        let feature = fx.commit("feature", &[write("x.txt", theirs)], "theirs");
        let want = merged.map(|text| {
            let want = fx.commit("want", &[write("x.txt", text)], "want");
            fx.commit_object(REPO, want).tree
        });

        // When
        let tree = fx
            .store
            .view(|tx| Ok(fx.git.merged_tree(tx, REPO, base, main, feature)?))
            .unwrap();

        // Then
        assert_eq!(tree, want, "{ours:?} {theirs:?}");
    }
}

#[test]
fn merges_carry_a_change_through_an_exact_rename_as_git_merge_ort_does() {
    let abcd = "a\nb\nc\nd\n";
    let file = |path: &str, text: &str, mode| FileChange::Write {
        path: path.to_owned(),
        data: text.as_bytes().into(),
        mode,
    };
    let edit = || vec![write("a.txt", "a\nB\nc\nd\n")];
    let link = || vec![file("a.txt", "target", EntryMode::Symlink)];
    let rename = |to: &str| vec![delete("a.txt"), write(to, abcd)];
    let executable = EntryMode::Executable;
    let regular = EntryMode::File;
    for (ours, theirs, merged) in [
        (
            rename("b.txt"),
            edit(),
            Some(("b.txt", "a\nB\nc\nd\n", regular)),
        ),
        (
            edit(),
            rename("b.txt"),
            Some(("b.txt", "a\nB\nc\nd\n", regular)),
        ),
        (
            rename("d/b.txt"),
            edit(),
            Some(("d/b.txt", "a\nB\nc\nd\n", regular)),
        ),
        (
            rename("b.txt"),
            rename("b.txt"),
            Some(("b.txt", abcd, regular)),
        ),
        (rename("b.txt"), vec![delete("a.txt")], None),
        (rename("b.txt"), rename("c.txt"), None),
        (
            rename("b.txt"),
            vec![write("a.txt", "a\nB\nc\nd\n"), write("b.txt", "x\n")],
            None,
        ),
        (
            rename("b.txt"),
            [edit(), vec![write("b.txt", "a\nB\nc\nd\n")]].concat(),
            Some(("b.txt", "a\nB\nc\nd\n", regular)),
        ),
        (
            [edit(), vec![write("b.txt", "a\nB\nc\nd\n")]].concat(),
            rename("b.txt"),
            Some(("b.txt", "a\nB\nc\nd\n", regular)),
        ),
        (
            rename("b.txt"),
            [edit(), vec![file("b.txt", "a\nB\nc\nd\n", executable)]].concat(),
            None,
        ),
        (rename("b.txt"), link(), None),
        (link(), rename("b.txt"), None),
        (
            rename("b.txt"),
            vec![file("a.txt", abcd, executable)],
            Some(("b.txt", abcd, executable)),
        ),
        (
            rename("b.txt"),
            vec![delete("a.txt"), file("b.txt", abcd, executable)],
            Some(("b.txt", abcd, executable)),
        ),
    ] {
        // Given a.txt changed on main and on feature from one base
        let fx = fixture();
        let base = fx.commit("main", &[write("a.txt", abcd)], "base");
        fx.branch(REPO, "refs/heads/feature", base);
        let main = fx.commit("main", &ours, "ours");
        let feature = fx.commit("feature", &theirs, "theirs");
        let want = merged.map(|(path, text, mode)| {
            let want = fx.commit("want", &[file(path, text, mode)], "want");
            fx.commit_object(REPO, want).tree
        });

        // When
        let (tree, found) = fx
            .store
            .view(|tx| {
                Ok((
                    fx.git.merged_tree(tx, REPO, base, main, feature)?,
                    fx.git.mergeable(tx, REPO, main, feature)?,
                ))
            })
            .unwrap();

        // Then
        assert_eq!((tree, found), (want, want.is_some()), "{ours:?} {theirs:?}");
    }
}

#[test]
fn merges_settle_a_rename_whose_new_path_the_other_side_also_fills_as_git_merge_ort_does() {
    let file = |path: &str, text: &str, mode| FileChange::Write {
        path: path.to_owned(),
        data: text.as_bytes().into(),
        mode,
    };
    let (regular, executable) = (EntryMode::File, EntryMode::Executable);
    let (abc, edited, def) = ("1\n2\n3\n", "1\n2\nX\n", "4\n5\n6\n");
    let link = || file("a", "b", EntryMode::Symlink);
    let one = || vec![write("a", abc)];
    let two = || vec![write("a", abc), write("b", def)];
    let renamed = |mode| vec![delete("a"), file("b", abc, mode)];
    let crossed = |a: &str, b: &str| {
        (
            vec![delete("a"), write("c", abc), write("b", a)],
            vec![delete("b"), write("c", def), write("a", b)],
        )
    };
    let (crossed_ours, crossed_theirs) = crossed(abc, def);
    let (equal_ours, equal_theirs) = crossed("7\n8\n9\n", "7\n8\n9\n");
    for (base, ours, theirs, merged, swapped) in [
        (two(), crossed_ours, crossed_theirs, None, None),
        (
            two(),
            equal_ours,
            equal_theirs,
            Some(vec![write("c", "7\n8\n9\n")]),
            Some(vec![write("c", "7\n8\n9\n")]),
        ),
        (
            one(),
            renamed(executable),
            vec![write("a", edited), file("b", edited, executable)],
            Some(vec![file("b", edited, executable)]),
            Some(vec![file("b", edited, executable)]),
        ),
        (
            one(),
            renamed(executable),
            vec![write("a", edited), write("b", edited)],
            None,
            None,
        ),
        (
            one(),
            renamed(regular),
            vec![file("a", edited, executable), file("b", edited, executable)],
            Some(vec![file("b", edited, executable)]),
            Some(vec![file("b", edited, executable)]),
        ),
        (
            one(),
            renamed(regular),
            vec![write("a", edited), file("b", abc, executable)],
            None,
            None,
        ),
        (
            one(),
            vec![link(), write("b", abc)],
            renamed(regular),
            Some(vec![link(), write("b", abc)]),
            Some(vec![link(), write("b", abc)]),
        ),
        (
            one(),
            renamed(regular),
            vec![link(), write("b", "other\n")],
            Some(vec![link(), write("b", "other\n")]),
            Some(vec![link(), write("b", "other\n")]),
        ),
        (
            one(),
            vec![write("a", "new\n"), write("b", abc)],
            renamed(regular),
            Some(vec![write("b", abc)]),
            Some(vec![write("b", "new\n")]),
        ),
        (
            one(),
            vec![file("a", "new\n", executable), write("b", abc)],
            renamed(regular),
            Some(vec![write("b", abc)]),
            Some(vec![file("b", "new\n", executable)]),
        ),
    ] {
        merges_as_git_does(&base, &ours, &theirs, merged.as_deref());
        merges_as_git_does(&base, &theirs, &ours, swapped.as_deref());
    }
}

#[test]
fn merges_keep_the_first_side_when_two_renames_bring_the_same_file_as_git_merge_ort_does() {
    let (abc, a_edited, b_edited) = ("1\n2\n3\n", "A\n2\n3\n", "1\n2\nB\n");
    let twins = vec![write("a", abc), write("b", abc)];
    let into_c = |from: &str, edit: Option<(&str, &str)>| {
        let mut changes = vec![delete(from), write("c", abc)];
        changes.extend(edit.map(|(path, text)| write(path, text)));
        changes
    };
    for (ours, theirs, merged, swapped) in [
        (
            into_c("a", Some(("b", b_edited))),
            into_c("b", Some(("a", a_edited))),
            a_edited,
            b_edited,
        ),
        (
            into_c("a", Some(("b", b_edited))),
            into_c("b", None),
            abc,
            b_edited,
        ),
    ] {
        merges_as_git_does(&twins, &ours, &theirs, Some(&[write("c", merged)]));
        merges_as_git_does(&twins, &theirs, &ours, Some(&[write("c", swapped)]));
    }
}

#[test]
fn merges_find_directory_renames_and_renames_across_a_same_named_directory_as_git_merge_ort_does() {
    let files = |list: &[(&str, &str)]| -> Vec<FileChange> {
        list.iter().map(|(path, text)| write(path, text)).collect()
    };
    let moves = |list: &[(&str, &str, &str)]| -> Vec<FileChange> {
        list.iter()
            .flat_map(|(from, to, text)| [delete(from), write(to, text)])
            .collect()
    };
    let dir = [("d/a", "1\n"), ("d/b", "2\n")];
    let moved_dir = moves(&[("d/a", "e/a", "1\n"), ("d/b", "e/b", "2\n")]);
    let added = files(&[("d/c", "3\n")]);
    for (base, ours, theirs, merged) in [
        (&dir[..], moved_dir.clone(), added.clone(), None),
        (
            &dir[..],
            moved_dir.clone(),
            files(&[("d/s/c", "3\n")]),
            Some(vec![("d/s/c", "3\n"), ("e/a", "1\n"), ("e/b", "2\n")]),
        ),
        (
            &dir[..],
            moves(&[("d/a", "e/a", "1\n")]),
            added.clone(),
            Some(vec![("d/b", "2\n"), ("d/c", "3\n"), ("e/a", "1\n")]),
        ),
        (
            &dir[..],
            [moves(&[("d/a", "e/a", "1\n")]), vec![delete("d/b")]].concat(),
            added.clone(),
            None,
        ),
        (
            &dir[..],
            moves(&[("d/a", "a", "1\n"), ("d/b", "b", "2\n")]),
            added.clone(),
            None,
        ),
        (
            &dir[..],
            moves(&[("d/a", "d/d/a", "1\n"), ("d/b", "d/d/b", "2\n")]),
            added.clone(),
            Some(vec![("d/c", "3\n"), ("d/d/a", "1\n"), ("d/d/b", "2\n")]),
        ),
        (
            &[("p/d/a", "1\n"), ("p/d/b", "2\n")][..],
            moves(&[("p/d/a", "q/d/a", "1\n"), ("p/d/b", "q/d/b", "2\n")]),
            files(&[("p/c", "3\n")]),
            None,
        ),
        (
            &[("d/a", "1\n"), ("d/b", "2\n"), ("z", "9\n")][..],
            moved_dir.clone(),
            moves(&[("z", "d/z", "9\n")]),
            None,
        ),
        (
            &[("a", "a\nb\n")][..],
            moves(&[("a", "a/x", "a\nb\n")]),
            files(&[("a", "a\nB\n")]),
            Some(vec![("a/x", "a\nB\n")]),
        ),
        (
            &[("a/x", "a\nb\n")][..],
            moves(&[("a/x", "a", "a\nb\n")]),
            files(&[("a/x", "a\nB\n")]),
            Some(vec![("a", "a\nB\n")]),
        ),
    ] {
        let merged = merged.map(|list| files(&list));
        merges_as_git_does(&files(base), &ours, &theirs, merged.as_deref());
    }
}

#[test]
fn merges_move_a_file_onto_a_directory_that_its_side_emptied_as_git_merge_ort_does() {
    let (abc, edited) = ("1\n2\n3\n", "1\n2\nX\n");
    let base = [write("a", abc), write("b/y", "2\n")];
    let onto_dir = |added: &[FileChange]| {
        [
            vec![delete("b/y"), delete("a"), write("b", abc)],
            added.to_vec(),
        ]
        .concat()
    };
    for (ours, theirs, merged) in [
        (
            onto_dir(&[write("c", "c\n")]),
            onto_dir(&[write("e", "e\n")]),
            vec![write("b", abc), write("c", "c\n"), write("e", "e\n")],
        ),
        (
            onto_dir(&[]),
            vec![write("a", edited)],
            vec![write("b", edited)],
        ),
    ] {
        merges_as_git_does(&base, &ours, &theirs, Some(&merged));
    }
}

#[test]
fn merges_move_a_file_into_the_place_of_files_that_its_side_removed_as_git_merge_ort_does() {
    let file = |path: &str, text: &str, mode| FileChange::Write {
        path: path.to_owned(),
        data: text.as_bytes().into(),
        mode,
    };
    let (regular, executable) = (EntryMode::File, EntryMode::Executable);
    let (abc, edited) = ("1\n2\n3\n", "1\n2\nX\n");
    let in_dir = || vec![write("d/a", abc), write("d/b", "2\n")];
    let under_file = || vec![write("p/a", abc), write("p/b", "2\n"), write("q", "3\n")];
    let into_dir = |mode| vec![delete("d/b"), delete("d/a"), file("d", abc, mode)];
    let into_file = |mode| vec![delete("q"), delete("p/a"), file("q/a", abc, mode)];
    for (base, ours, theirs, merged) in [
        (
            in_dir(),
            into_dir(regular),
            [into_dir(regular), vec![write("x", "x\n")]].concat(),
            Some(vec![write("d", abc), write("x", "x\n")]),
        ),
        (
            in_dir(),
            into_dir(regular),
            into_dir(executable),
            Some(vec![file("d", abc, executable)]),
        ),
        (
            under_file(),
            into_file(regular),
            into_file(executable),
            Some(vec![write("p/b", "2\n"), file("q/a", abc, executable)]),
        ),
        (
            in_dir(),
            into_dir(regular),
            vec![write("d/a", edited)],
            Some(vec![write("d", edited)]),
        ),
        (
            in_dir(),
            vec![write("d/a", edited)],
            into_dir(regular),
            Some(vec![write("d", edited)]),
        ),
        (
            in_dir(),
            into_dir(regular),
            vec![write("d/a", edited), delete("d/b")],
            Some(vec![write("d", edited)]),
        ),
        (
            in_dir(),
            into_dir(regular),
            vec![write("d/a", edited), write("d/b", "B\n")],
            None,
        ),
        (
            in_dir(),
            into_dir(regular),
            vec![write("d/a", edited), write("d/c", "C\n")],
            None,
        ),
        (
            under_file(),
            into_file(regular),
            vec![write("p/a", edited)],
            Some(vec![write("p/b", "2\n"), write("q/a", edited)]),
        ),
        (
            under_file(),
            into_file(regular),
            vec![write("p/a", edited), delete("q")],
            Some(vec![write("p/b", "2\n"), write("q/a", edited)]),
        ),
        (
            under_file(),
            into_file(regular),
            vec![write("p/a", edited), write("q", "Q\n")],
            None,
        ),
    ] {
        merges_as_git_does(&base, &ours, &theirs, merged.as_deref());
    }
}

#[test]
fn merges_move_a_file_into_a_path_that_another_rename_of_its_side_frees_as_git_merge_ort_does() {
    let (abc, edited, def, changed) = ("1\n2\n3\n", "1\n2\nX\n", "4\n5\n6\n", "4\n5\nY\n");
    let edit_both = |first: &str| vec![write(first, edited), write("b", changed)];
    for (base, ours, theirs, merged) in [
        (
            vec![write("a/f", abc), write("b", def)],
            vec![delete("a/f"), write("c", abc), delete("b"), write("a", def)],
            edit_both("a/f"),
            Some(vec![write("a", changed), write("c", edited)]),
        ),
        (
            vec![write("a", abc), write("b", def)],
            vec![delete("a"), write("c", abc), delete("b"), write("a/x", def)],
            edit_both("a"),
            Some(vec![write("a/x", changed), write("c", edited)]),
        ),
        (
            vec![write("a/f", abc), write("b", def)],
            vec![delete("a/f"), write("c", abc), delete("b"), write("a", def)],
            [edit_both("a/f"), vec![write("a/g", "new\n")]].concat(),
            None,
        ),
    ] {
        merges_as_git_does(&base, &ours, &theirs, merged.as_deref());
        merges_as_git_does(&base, &theirs, &ours, merged.as_deref());
    }
}

#[test]
fn merges_put_a_file_or_a_directory_where_both_sides_emptied_the_other_as_git_merge_ort_does() {
    let (abc, def, changed) = ("1\n2\n3\n", "4\n5\n6\n", "4\n5\nY\n");
    let in_dir = || vec![write("d/f", abc), write("e", def)];
    let into_file = || vec![delete("d/f"), write("d", "new\n")];
    for (base, ours, theirs, merged) in [
        (
            in_dir(),
            into_file(),
            vec![delete("d/f"), write("e", changed)],
            Some(vec![write("d", "new\n"), write("e", changed)]),
        ),
        (in_dir(), into_file(), vec![write("d/g", "x\n")], None),
        (in_dir(), into_file(), vec![write("d/f", "1\n2\nX\n")], None),
        (
            vec![write("d", abc), write("e", def)],
            vec![delete("d"), write("d/g", "x\n")],
            vec![delete("d"), write("e", changed)],
            Some(vec![write("d/g", "x\n"), write("e", changed)]),
        ),
    ] {
        merges_as_git_does(&base, &ours, &theirs, merged.as_deref());
        merges_as_git_does(&base, &theirs, &ours, merged.as_deref());
    }
}

#[test]
fn merges_keep_a_directory_rename_from_a_side_that_the_other_side_renamed_as_git_merge_ort_does() {
    let files = |list: &[(&str, &str)]| -> Vec<FileChange> {
        list.iter().map(|(path, text)| write(path, text)).collect()
    };
    let moves = |list: &[(&str, &str)]| -> Vec<FileChange> {
        list.iter()
            .flat_map(|(from, to)| [delete(from), write(to, from)])
            .collect()
    };
    let base =
        |list: &[&str]| -> Vec<FileChange> { list.iter().map(|path| write(path, path)).collect() };
    let x_to_y = moves(&[("x/a", "y/a")]);
    for (start, ours, theirs, merged) in [
        (
            base(&["x/a", "y/b"]),
            x_to_y.clone(),
            moves(&[("y/b", "x/b")]),
            Some(vec![("x/b", "y/b"), ("y/a", "x/a")]),
        ),
        (
            base(&["x/a", "y/b"]),
            x_to_y.clone(),
            [moves(&[("y/b", "x/b")]), files(&[("x/c", "c")])].concat(),
            Some(vec![("x/b", "y/b"), ("x/c", "c"), ("y/a", "x/a")]),
        ),
        (
            base(&["x/a", "y/b", "y/c"]),
            x_to_y.clone(),
            moves(&[("y/b", "x/b")]),
            None,
        ),
        (
            base(&["x/s/a", "y/b"]),
            moves(&[("x/s/a", "y/s/a")]),
            moves(&[("y/b", "x/b")]),
            None,
        ),
        (
            base(&["x/a", "y/b"]),
            moves(&[("x/a", "z/a")]),
            moves(&[("y/b", "x/b")]),
            None,
        ),
        (
            base(&["x/a", "y/b", "y/c", "y/e"]),
            x_to_y.clone(),
            moves(&[("y/b", "x/b"), ("y/c", "x/c"), ("y/e", "z/e")]),
            Some(vec![
                ("x/b", "y/b"),
                ("x/c", "y/c"),
                ("y/a", "x/a"),
                ("z/e", "y/e"),
            ]),
        ),
        (
            base(&["x/a", "y/b", "y/c", "y/e"]),
            x_to_y.clone(),
            moves(&[("y/b", "x/b"), ("y/c", "z/c"), ("y/e", "z/e")]),
            None,
        ),
        (
            base(&["x/a", "y/b", "y/c"]),
            x_to_y.clone(),
            moves(&[("y/b", "x/b"), ("y/c", "z/c")]),
            None,
        ),
    ] {
        let merged = merged.map(|list| files(&list));
        merges_as_git_does(&start, &ours, &theirs, merged.as_deref());
    }
}

#[test]
fn merges_take_a_directory_rename_only_where_git_merge_ort_looks_for_one() {
    let files = |list: &[(&str, &str)]| -> Vec<FileChange> {
        list.iter().map(|(path, text)| write(path, text)).collect()
    };
    let moves = |list: &[(&str, &str)]| -> Vec<FileChange> {
        list.iter()
            .flat_map(|(from, to)| [delete(from), write(to, from)])
            .collect()
    };
    let base =
        |list: &[&str]| -> Vec<FileChange> { list.iter().map(|path| write(path, path)).collect() };
    let nested = files(&[("B/n/s/f", "f")]);
    let away = [moves(&[("B/n/k", "Q/x/k")]), vec![delete("B/m")]].concat();
    let split = [
        moves(&[("B/n/k1", "Q/k1"), ("B/n/k2", "R/k2")]),
        vec![delete("B/m")],
    ]
    .concat();
    for (start, ours, theirs, merged) in [
        (
            base(&["d/a", "d/b", "d/c"]),
            moves(&[("d/a", "e/a"), ("d/b", "e/b"), ("d/c", "f/c")]),
            files(&[("d/x", "x")]),
            None,
        ),
        (
            base(&["d/a", "d/b"]),
            moves(&[("d/a", "e/a"), ("d/b", "f/b")]),
            files(&[("o", "o")]),
            Some(vec![("e/a", "d/a"), ("f/b", "d/b"), ("o", "o")]),
        ),
        (
            base(&["B/n/k", "B/m"]),
            [nested.clone(), files(&[("B/z", "z")])].concat(),
            away.clone(),
            None,
        ),
        (
            base(&["B/n/k", "B/m"]),
            nested.clone(),
            away.clone(),
            Some(vec![("B/n/s/f", "f"), ("Q/x/k", "B/n/k")]),
        ),
        (
            base(&["B/n/k1", "B/n/k2", "B/m"]),
            files(&[("B/z", "z")]),
            split.clone(),
            None,
        ),
        (
            base(&["B/n/k1", "B/n/k2", "B/m"]),
            files(&[("o", "o")]),
            split.clone(),
            Some(vec![("Q/k1", "B/n/k1"), ("R/k2", "B/n/k2"), ("o", "o")]),
        ),
        (
            base(&["d/s/a", "d/b"]),
            moves(&[("d/s/a", "e/s/a"), ("d/b", "e/b")]),
            files(&[("d/t/c", "c")]),
            Some(vec![("d/t/c", "c"), ("e/b", "d/b"), ("e/s/a", "d/s/a")]),
        ),
    ] {
        let merged = merged.map(|list| files(&list));
        merges_as_git_does(&start, &ours, &theirs, merged.as_deref());
    }
}

fn merges_as_git_does(
    base: &[FileChange],
    ours: &[FileChange],
    theirs: &[FileChange],
    merged: Option<&[FileChange]>,
) {
    // Given a base, then changes on main and on feature
    let fx = fixture();
    let start = fx.commit("main", base, "base");
    fx.branch(REPO, "refs/heads/feature", start);
    let main = fx.commit("main", ours, "ours");
    let feature = fx.commit("feature", theirs, "theirs");
    let want = merged.map(|files| {
        let want = fx.commit("want", files, "want");
        fx.commit_object(REPO, want).tree
    });

    // When
    let (tree, found) = fx
        .store
        .view(|tx| {
            Ok((
                fx.git.merged_tree(tx, REPO, start, main, feature)?,
                fx.git.mergeable(tx, REPO, main, feature)?,
            ))
        })
        .unwrap();

    // Then
    assert_eq!((tree, found), (want, want.is_some()), "{ours:?} {theirs:?}");
}

#[test]
fn changes_within_holds_only_for_changes_that_the_diff_from_the_origin_shows() {
    let x = |text: &str| vec![write("x.txt", text)];
    let other = || vec![write("o.txt", "o\n")];
    let renamed = vec![delete("p.txt"), write("q.txt", "a\nb\n")];
    let executable = |path: &str| FileChange::Write {
        path: path.to_owned(),
        data: b"a\nb\n".as_slice().into(),
        mode: EntryMode::Executable,
    };
    for (origin, base, head, within) in [
        (
            vec![executable("p.txt")],
            vec![write("p.txt", "a\nb\n")],
            vec![delete("p.txt"), executable("q.txt")],
            false,
        ),
        (
            vec![write("p.txt", "a\nb\n")],
            vec![executable("p.txt")],
            vec![delete("p.txt"), executable("q.txt")],
            true,
        ),
        (
            vec![write("p.txt", "a\nb\n")],
            vec![executable("p.txt")],
            vec![delete("p.txt")],
            false,
        ),
        (x("a\nb\nc\n"), x("A\nb\nc\n"), x("A\nB\nc\n"), true),
        (x("a\nb\nc\n"), x("A\nb\nc\n"), x("A\nb\nC\n"), true),
        (x("a\nb\n"), x("Z\nb\n"), x("A\nb\n"), false),
        (x("a\n"), x("a\nX\n"), x("a\n"), false),
        (x("a\n"), x("a\nY\n"), x("a\nZ\n"), false),
        (other(), x("a\n"), x("a\nb\n"), true),
        (other(), x("a\n"), x("A\n"), false),
        (other(), x(""), vec![delete("x.txt")], false),
        (
            x("a\nx\nx\n    y\nz\n"),
            x("a\nx\nx\n    Y\nz\n"),
            x("a\nx\n    Y\nz\n"),
            false,
        ),
        (x(""), vec![delete("x.txt")], x(""), false),
        (
            vec![write("p.txt", "a\nb\n")],
            renamed,
            vec![write("q.txt", "a\nB\n")],
            true,
        ),
        (
            vec![write("p.txt", "a\nb\n")],
            vec![delete("p.txt")],
            vec![write("q.txt", "a\nb\n")],
            false,
        ),
        (
            vec![write("p.txt", "a\nb\n")],
            vec![write("q.txt", "a\nb\n")],
            vec![delete("p.txt")],
            false,
        ),
        (
            vec![write("p.txt", "a\nb\n"), write("o.txt", "o\n")],
            vec![write("o.txt", "O\n")],
            vec![delete("p.txt"), write("q.txt", "a\nb\n")],
            true,
        ),
        (
            vec![write("p.txt", "a\nb\n")],
            vec![delete("p.txt"), write("q.txt", "a\n")],
            vec![write("q.txt", "a\nb\n")],
            false,
        ),
        (
            vec![write("p.txt", "a\nb\n")],
            vec![write("p.txt", "a\n"), write("q.txt", "a\nb\n")],
            vec![delete("p.txt")],
            false,
        ),
    ] {
        // Given a history of origin, then base, then head
        let fx = fixture();
        let origin_id = fx.commit("main", &origin, "origin");
        let base_id = fx.commit("main", &base, "base");
        let head_id = fx.commit("main", &head, "head");

        // When
        let found = fx
            .store
            .view(|tx| {
                Ok(fx
                    .git
                    .changes_within(tx, REPO, origin_id, base_id, head_id)?)
            })
            .unwrap();

        // Then
        assert_eq!(found, within, "{base:?} {head:?}");
    }
}

#[test]
fn merged_tree_joins_a_mode_change_with_a_binary_change_of_one_file() {
    // Given a binary file whose mode main changes and whose bytes feature changes
    let file = |data: &[u8], mode| FileChange::Write {
        path: "x.bin".to_owned(),
        data: data.into(),
        mode,
    };
    let fx = fixture();
    let base = fx.commit("main", &[file(b"\0old", EntryMode::File)], "base");
    fx.branch(REPO, "refs/heads/feature", base);
    fx.branch(REPO, "refs/heads/want", base);
    let main = fx.commit("main", &[file(b"\0old", EntryMode::Executable)], "ours");
    let feature = fx.commit("feature", &[file(b"\0new", EntryMode::File)], "theirs");
    let want = fx.commit("want", &[file(b"\0new", EntryMode::Executable)], "want");

    // When
    let tree = fx
        .store
        .view(|tx| Ok(fx.git.merged_tree(tx, REPO, base, main, feature)?))
        .unwrap();

    // Then
    assert_eq!(tree, Some(fx.commit_object(REPO, want).tree));
}

#[test]
fn log_follows_first_parents_or_committer_time() {
    let fx = fixture();
    let (base, main, feature) = divergent(&fx);
    let merged = fx
        .store
        .update(|tx| Ok(fx.git.merge(tx, REPO, ALICE, "main", "feature", "m")?))
        .unwrap()
        .commit;

    let (first, all) = fx
        .store
        .view(|tx| {
            let ids = |first_parent| -> Result<Vec<ObjectId>, GitError> {
                Ok(fx
                    .git
                    .log(tx, REPO, merged, first_parent, 100)?
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect())
            };
            Ok((ids(true)?, ids(false)?))
        })
        .unwrap();

    assert_eq!(first, [merged, main, base]);
    assert_eq!(all.len(), 5);
    assert_eq!(all[0], merged);
    assert_eq!(all.last(), Some(&base));
    assert!(all.contains(&feature));
}

#[test]
fn web_flow_signatures_verify_against_the_published_key() {
    let fx = fixture();
    let signed = fx
        .store
        .update(|tx| {
            Ok(fx.git.commit(
                tx,
                REPO,
                ALICE,
                "main",
                None,
                &[write("a", "1")],
                "signed",
                &alice(),
                &Signature::web_flow(MERGE_TIME),
                true,
            )?)
        })
        .unwrap();
    let commit = fx.commit_object(REPO, signed);

    let node = fx.git.signature(REPO, signed, &commit).unwrap();
    assert_eq!(node.state, SignatureState::Valid);
    assert!(node.was_signed_by_github);
    assert!(!node.payload.contains("gpgsig"));
    let (key, _) = SignedPublicKey::from_string(&fx.git.web_flow_public_key().unwrap()).unwrap();
    let (detached, _) = DetachedSignature::from_string(&node.signature).unwrap();
    assert!(detached.verify(&key, node.payload.as_bytes()).is_ok());

    let unsigned = Commit {
        gpg_signature: None,
        ..(*commit).clone()
    };
    assert_eq!(fx.git.verification(&unsigned), SignatureState::Unsigned);
    assert_eq!(fx.git.signature(REPO, signed, &unsigned), None);
    let tampered = Commit {
        message: "changed".to_owned(),
        ..(*commit).clone()
    };
    assert_eq!(fx.git.verification(&tampered), SignatureState::Invalid);
    let foreign = crate::sign::WebFlow::from_seed(7).unwrap();
    let payload = crate::encode::commit_bytes(&unsigned).unwrap();
    let by_other_key = Commit {
        gpg_signature: Some(foreign.sign(&payload, MERGE_TIME).unwrap()),
        ..unsigned.clone()
    };
    assert_eq!(
        fx.git.verification(&by_other_key),
        SignatureState::UnknownKey
    );
    let garbage = Commit {
        gpg_signature: Some("not a signature".to_owned()),
        ..unsigned
    };
    assert_eq!(fx.git.verification(&garbage), SignatureState::MalformedSig);
    assert_eq!(SignatureState::MalformedSig.as_str(), "malformed_signature");
    assert_eq!(
        serde_json::to_value(SignatureState::MalformedSig).unwrap(),
        json!("MALFORMED_SIG")
    );
}

#[test]
fn a_fork_shares_objects_with_its_parent_and_keeps_its_own_refs() {
    let fx = fixture();
    let main = fx.commit("main", &[write("a", "1")], "1");
    fx.branch(FORK, "refs/heads/feat", main);

    let pushed = fx
        .commit_as(FORK, "feat", &[write("b", "2")], "fork only", &alice())
        .unwrap();

    fx.store
        .view(|tx| {
            assert!(fx.git.object(tx, REPO, pushed).is_ok());
            let cmp = fx.git.compare(tx, REPO, main, pushed)?;
            assert_eq!(
                (cmp.ahead_by, cmp.behind_by, cmp.merge_base),
                (1, 0, Some(main))
            );
            assert_eq!(cmp.files.len(), 1);
            assert_eq!(
                fx.git.resolve_ref(tx, REPO, "refs/heads/feat"),
                Err(GitError::NotFound)
            );
            assert_eq!(
                fx.git.resolve_ref(tx, FORK, "refs/heads/main"),
                Err(GitError::NotFound)
            );
            assert_eq!(fx.git.object(tx, OTHER, pushed), Err(GitError::NotFound));
            assert!(fx.git.expression(tx, REPO, &format!("{pushed}:b")).is_ok());
            Ok(())
        })
        .unwrap();
}

fn events(fx: &Fx, change: &RefChange) -> Vec<(&'static str, i64, Option<i64>, Value)> {
    fx.store
        .view(|tx| {
            let odb = fx.git.odb(tx, change.repo_id);
            Ok(crate::events::for_change(tx, &odb, change)?
                .into_iter()
                .map(|e| {
                    assert_eq!(e.repo_id, Some(change.repo_id));
                    assert_eq!((e.app_id, e.installation_id, e.action), (None, None, None));
                    (e.name, e.sender_id, e.org_id, Value::Object(e.payload))
                })
                .collect())
        })
        .unwrap()
}

fn commit_ids(payload: &Value) -> Vec<String> {
    payload["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| c["id"].as_str().unwrap_or("").to_owned())
        .collect()
}

#[test]
fn a_new_branch_sends_push_and_create() {
    let fx = fixture();
    let c1 = fx
        .commit_as(
            REPO,
            "main",
            &[write("a.txt", "1"), write("b.txt", "1")],
            "first\n",
            &alice(),
        )
        .unwrap();
    let change = fx.seen().pop().unwrap();

    let sent = events(&fx, &change);

    assert_eq!(sent.len(), 2);
    let (name, sender, org, push) = &sent[0];
    assert_eq!((*name, *sender, *org), ("push", ALICE, Some(ORG)));
    assert_eq!(push["ref"], "refs/heads/main");
    assert_eq!(push["before"], ObjectId::NULL.to_string());
    assert_eq!(push["after"], c1.to_string());
    assert_eq!(
        (
            push["created"].clone(),
            push["deleted"].clone(),
            push["forced"].clone()
        ),
        (json!(true), json!(false), json!(false))
    );
    assert_eq!(push["base_ref"], Value::Null);
    assert_eq!(
        push["compare"],
        "https://github.com/octo-org/r/compare/main"
    );
    assert_eq!(
        push["pusher"],
        json!({"name": "alice", "email": "alice@example.com"})
    );
    assert_eq!(commit_ids(push), [c1.to_string()]);
    let head = &push["head_commit"];
    assert_eq!(head["id"], c1.to_string());
    assert_eq!(head["message"], "first\n");
    assert_eq!(head["timestamp"], "2026-01-01T00:00:00Z");
    assert_eq!(
        head["url"],
        format!("https://github.com/octo-org/r/commit/{c1}")
    );
    assert_eq!(
        head["author"],
        json!({"name": "Alice", "email": "alice@example.com", "username": "alice"})
    );
    assert_eq!(head["added"], json!(["a.txt", "b.txt"]));
    assert_eq!(
        (head["removed"].clone(), head["modified"].clone()),
        (json!([]), json!([]))
    );
    assert_eq!(head["distinct"], true);
    let (name, sender, _, create) = &sent[1];
    assert_eq!((*name, *sender), ("create", ALICE));
    assert_eq!(
        create,
        &json!({"ref": "main", "ref_type": "branch", "master_branch": "main", "description": "the repo", "pusher_type": "user"})
    );
}

#[test]
fn a_push_lists_only_the_new_commits_with_their_file_changes() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a.txt", "1"), write("gone.txt", "x")], "1");
    let c2 = fx.commit("main", &[write("a.txt", "2"), write("new.txt", "n")], "2");
    let c3 = fx.commit("main", &[delete("gone.txt")], "3");
    let change = RefChange {
        repo_id: REPO,
        sender: ALICE,
        name: "refs/heads/main".to_owned(),
        old: Some(c1),
        new: Some(c3),
        forced: false,
    };

    let sent = events(&fx, &change);

    assert_eq!(sent.len(), 1);
    let (name, sender, _, push) = &sent[0];
    assert_eq!((*name, *sender), ("push", ALICE));
    assert_eq!(
        push["pusher"],
        json!({"name": "alice", "email": "alice@example.com"})
    );
    assert_eq!(
        push["head_commit"]["author"]["email"],
        "seed@hubdouble.invalid"
    );
    assert_eq!(commit_ids(push), [c2.to_string(), c3.to_string()]);
    assert_eq!(push["commits"][0]["added"], json!(["new.txt"]));
    assert_eq!(push["commits"][0]["modified"], json!(["a.txt"]));
    assert_eq!(push["commits"][1]["removed"], json!(["gone.txt"]));
    assert_eq!(
        push["compare"],
        format!(
            "https://github.com/octo-org/r/compare/{}...{}",
            &c1.to_string()[..12],
            &c3.to_string()[..12]
        )
    );
}

#[test]
fn a_push_by_a_deleted_account_names_the_ghost_user_as_its_pusher() {
    // Given a push whose sender has no account any more
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a.txt", "1")], "1");
    let change = RefChange {
        repo_id: REPO,
        sender: 999_999,
        name: "refs/heads/main".to_owned(),
        old: None,
        new: Some(c1),
        forced: false,
    };

    // When its events render
    let sent = events(&fx, &change);

    // Then the push names the ghost user as its pusher
    let (name, _, _, push) = &sent[0];
    assert_eq!(*name, "push");
    assert_eq!(push["pusher"], json!({"name": "ghost", "email": null}));
}

#[test]
fn a_forced_push_a_delete_and_a_tag_carry_their_flags() {
    let fx = fixture();
    let c1 = fx.commit("main", &[write("a", "1")], "1");
    let c2 = fx.commit("main", &[write("a", "2")], "2");
    fx.update_ref("refs/heads/main", Some(c2), Some(c1), true)
        .unwrap();
    let forced = fx.seen().pop().unwrap();
    fx.update_ref("refs/heads/main", Some(c1), None, false)
        .unwrap();
    let deleted = fx.seen().pop().unwrap();
    fx.update_ref("refs/heads/keep", None, Some(c2), false)
        .unwrap();
    fx.update_ref("refs/tags/v1", None, Some(c2), false)
        .unwrap();
    let tagged = fx.seen().pop().unwrap();
    fx.update_ref("refs/pull/1/head", None, Some(c2), false)
        .unwrap();
    let pull = fx.seen().pop().unwrap();

    let forced = &events(&fx, &forced)[0].3;
    assert_eq!(
        (forced["forced"].clone(), commit_ids(forced).len()),
        (json!(true), 0)
    );
    assert_eq!(forced["head_commit"]["id"], c1.to_string());

    let deleted = events(&fx, &deleted);
    let names: Vec<_> = deleted.iter().map(|e| e.0).collect();
    assert_eq!(names, ["push", "delete"]);
    assert_eq!(
        (&deleted[1].3["ref"], &deleted[1].3["ref_type"]),
        (&json!("main"), &json!("branch"))
    );
    let deleted = &deleted[0].3;
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["after"], ObjectId::NULL.to_string());
    assert_eq!(deleted["head_commit"], Value::Null);
    assert_eq!(deleted["commits"], json!([]));

    let tagged = events(&fx, &tagged);
    assert_eq!(tagged.len(), 2);
    assert_eq!(tagged[0].3["ref"], "refs/tags/v1");
    assert_eq!(tagged[0].3["commits"], json!([]));
    assert_eq!(tagged[1].3["ref_type"], "tag");
    assert_eq!(tagged[1].3["ref"], "v1");

    assert_eq!(events(&fx, &pull).len(), 0);
}

#[test]
fn a_commit_in_another_zone_has_its_local_timestamp() {
    let fx = fixture();
    let zoned = Signature {
        time: Timestamp::SEED,
        offset_minutes: -270,
        ..Signature::seed()
    };
    let c1 = fx
        .commit_as(REPO, "main", &[write("a", "1")], "1", &zoned)
        .unwrap();
    let change = fx.seen().pop().unwrap();
    assert_eq!(change.new, Some(c1));
    assert_eq!(
        events(&fx, &change)[0].3["head_commit"]["timestamp"],
        "2025-12-31T19:30:00-04:30"
    );
}

#[test]
fn write_tree_and_write_commit_refuse_missing_objects() {
    let fx = fixture();
    fx.store
        .view(|tx| {
            let missing = ObjectId([9; 20]);
            let entry = |mode| TreeEntry {
                name: "x".to_owned(),
                mode,
                id: missing,
            };
            assert_eq!(
                fx.git.write_tree(tx, REPO, &[entry(EntryMode::File)]),
                Err(GitError::NotFound)
            );
            assert!(
                fx.git
                    .write_tree(tx, REPO, &[entry(EntryMode::Submodule)])
                    .is_ok()
            );
            let blob = fx.git.write_blob(tx, REPO, b"x")?;
            let as_tree = TreeEntry {
                name: "x".to_owned(),
                mode: EntryMode::Tree,
                id: blob,
            };
            assert_eq!(
                fx.git.write_tree(tx, REPO, &[as_tree]),
                Err(GitError::WrongKind)
            );
            let tree = fx.git.write_tree(tx, REPO, &[])?;
            let commit = Commit {
                tree,
                parents: vec![missing],
                author: Signature::seed(),
                committer: Signature::seed(),
                message: String::new(),
                gpg_signature: None,
            };
            assert_eq!(
                fx.git.write_commit(tx, REPO, &commit),
                Err(GitError::NotFound)
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn read_jobs_run_once_per_subject_and_only_for_the_request_that_asked() {
    // Given two requests whose reads ask for jobs, and a third that fails after its read asked
    let fx = fixture();
    let first = ReadJobs::default();
    first.ask(mark, 7, 1);
    first.ask(mark, 7, 1);
    first.ask(mark, 7, 2);
    first.ask(mark, 3, 1);
    let second = ReadJobs::default();
    second.ask(mark, 7, 1);
    let failed = ReadJobs::default();
    failed.ask(mark, 9, 1);
    drop(failed);
    // When the two requests run their jobs, the second first
    second.run(&fx.git, &fx.store).unwrap();
    first.run(&fx.git, &fx.store).unwrap();
    // Then each request ran its own jobs once per subject and generation, with the generation its read saw, and the failed request's job never ran
    let ran = fx.store.view(|tx| Ok(tx.table::<Ran>().0.clone()));
    assert_eq!(ran, Ok(vec![(7, 1), (3, 1), (7, 1), (7, 2)]));
}

fn archived(fx: &Fx, id: ObjectId, format: ArchiveFormat) -> Vec<u8> {
    fx.store
        .view(|tx| {
            Ok(archive_commit(
                &fx.git,
                tx,
                REPO,
                id,
                "octo-org-r-abc1234",
                format,
            )?)
        })
        .unwrap()
}

fn archive_fixture() -> (Fx, ObjectId) {
    let fx = fixture();
    let mode = |path: &str, text: &str, mode| FileChange::Write {
        path: path.to_owned(),
        data: text.as_bytes().into(),
        mode,
    };
    let head = fx.commit(
        "main",
        &[
            write("README.md", "hello\n"),
            write("docs/deep/guide.md", &"words ".repeat(200)),
            mode("bin/run", "#!/bin/sh\n", EntryMode::Executable),
            mode("link", "README.md", EntryMode::Symlink),
        ],
        "first",
    );
    (fx, head)
}

/// Each entry of a zip file as (name, mode, content), read by the layout of PKWARE's APPNOTE,
/// and the archive comment.
fn read_zip(bytes: &[u8]) -> (Vec<(String, u32, Vec<u8>)>, String) {
    let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let end = (0..bytes.len() - 21)
        .rev()
        .find(|at| u32_at(*at) == 0x0605_4b50)
        .unwrap();
    let comment_len = usize::from(u16_at(end + 20));
    let comment = String::from_utf8(bytes[end + 22..end + 22 + comment_len].to_vec()).unwrap();
    let mut at = u32_at(end + 16) as usize;
    let mut entries = Vec::new();
    for _ in 0..u16_at(end + 10) {
        assert_eq!(u32_at(at), 0x0201_4b50);
        let (method, crc) = (u16_at(at + 10), u32_at(at + 16));
        let (stored, size) = (u32_at(at + 20) as usize, u32_at(at + 24) as usize);
        let name_len = usize::from(u16_at(at + 28));
        let skip = name_len + usize::from(u16_at(at + 30)) + usize::from(u16_at(at + 32));
        let mode = u32_at(at + 38) >> 16;
        let local = u32_at(at + 42) as usize;
        let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec()).unwrap();
        assert_eq!(u32_at(local), 0x0403_4b50);
        let data_at =
            local + 30 + usize::from(u16_at(local + 26)) + usize::from(u16_at(local + 28));
        let raw = &bytes[data_at..data_at + stored];
        let content = match method {
            0 => raw.to_vec(),
            8 => {
                let mut out = Vec::new();
                std::io::Read::read_to_end(&mut flate2::read::DeflateDecoder::new(raw), &mut out)
                    .unwrap();
                out
            }
            other => panic!("method {other}"),
        };
        assert_eq!(content.len(), size, "{name}");
        let mut sum = flate2::Crc::new();
        sum.update(&content);
        assert_eq!(sum.sum(), crc, "{name}");
        entries.push((name, mode, content));
        at += 46 + skip;
    }
    (entries, comment)
}

#[test]
fn a_tarball_holds_the_tree_under_the_prefix_as_git_archive_writes_it() {
    // Given a commit with a file, a nested file, an executable and a symlink
    let (fx, head) = archive_fixture();

    // When its tarball is written and read back
    let bytes = archived(&fx, head, ArchiveFormat::TarGz);
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
    let mut entries = Vec::new();
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        let h = entry.header().clone();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut content).unwrap();
        let link = entry
            .link_name()
            .unwrap()
            .map(|l| l.to_string_lossy().into_owned());
        entries.push((
            path,
            h.entry_type(),
            h.mode().unwrap(),
            h.mtime().unwrap(),
            content,
            link,
        ));
    }

    // Then the pax global header carries the commit ID, and each entry its mode, time and content
    let (global, rest) = entries.split_first().unwrap();
    assert_eq!(global.1, tar::EntryType::XGlobalHeader);
    assert_eq!(global.4, format!("52 comment={head}\n").into_bytes());
    let seed = u64::try_from(Timestamp::SEED.unix()).unwrap();
    assert!(rest.iter().all(|e| e.3 == seed));
    let p = |s: &str| format!("octo-org-r-abc1234/{s}");
    let summary: Vec<_> = rest
        .iter()
        .map(|(path, kind, mode, _, content, link)| {
            (path.clone(), *kind, *mode, content.len(), link.clone())
        })
        .collect();
    let dir = tar::EntryType::Directory;
    let file = tar::EntryType::Regular;
    assert_eq!(
        summary,
        [
            (p(""), dir, 0o775, 0, None),
            (p("README.md"), file, 0o664, 6, None),
            (p("bin/"), dir, 0o775, 0, None),
            (p("bin/run"), file, 0o775, 10, None),
            (p("docs/"), dir, 0o775, 0, None),
            (p("docs/deep/"), dir, 0o775, 0, None),
            (p("docs/deep/guide.md"), file, 0o664, 1200, None),
            (
                p("link"),
                tar::EntryType::Symlink,
                0o777,
                0,
                Some("README.md".to_owned())
            ),
        ]
    );
    assert_eq!(rest[1].4, b"hello\n");
}

#[test]
fn a_zipball_holds_the_same_tree_with_unix_modes_and_the_commit_as_comment() {
    // Given the same commit
    let (fx, head) = archive_fixture();

    // When its zipball is written and read back
    let (entries, comment) = read_zip(&archived(&fx, head, ArchiveFormat::Zip));

    // Then the comment is the commit ID, and each entry keeps its mode and content
    assert_eq!(comment, head.to_string());
    let p = |s: &str| format!("octo-org-r-abc1234/{s}");
    let summary: Vec<_> = entries
        .iter()
        .map(|(name, mode, content)| (name.clone(), *mode, content.len()))
        .collect();
    assert_eq!(
        summary,
        [
            (p(""), 0o040_775, 0),
            (p("README.md"), 0o100_664, 6),
            (p("bin/"), 0o040_775, 0),
            (p("bin/run"), 0o100_775, 10),
            (p("docs/"), 0o040_775, 0),
            (p("docs/deep/"), 0o040_775, 0),
            (p("docs/deep/guide.md"), 0o100_664, 1200),
            (p("link"), 0o120_777, 9),
        ]
    );
    assert_eq!(entries[7].2, b"README.md");
    assert_eq!(entries[6].2, "words ".repeat(200).into_bytes());
}

#[test]
fn an_archive_of_an_object_that_is_not_a_commit_fails() {
    // Given the ID of a blob and an ID the repository lacks
    let (fx, _) = archive_fixture();
    let blob = fx
        .store
        .view(|tx| Ok(fx.git.write_blob(tx, REPO, b"hello\n")?))
        .unwrap();

    // Then neither archives
    for (id, want) in [
        (blob, GitError::WrongKind),
        (oid(&"1".repeat(40)), GitError::NotFound),
    ] {
        let got = fx.store.view(|tx| {
            Ok(archive_commit(
                &fx.git,
                tx,
                REPO,
                id,
                "p",
                ArchiveFormat::TarGz,
            ))
        });
        assert_eq!(got.unwrap().err(), Some(want));
    }
}

#[test]
fn a_zip_entry_time_is_the_dos_time_of_the_archive_time() {
    // Given an archive at 2026-01-01T13:45:30Z
    let mut zip = Archive::new(ArchiveFormat::Zip, Timestamp(1_767_275_130), None).unwrap();
    zip.file("a", b"x", false).unwrap();
    let bytes = zip.finish().unwrap();

    // Then the local header has DOS time 13:45:30 and date 2026-01-01
    let time = u16::from_le_bytes([bytes[10], bytes[11]]);
    let date = u16::from_le_bytes([bytes[12], bytes[13]]);
    assert_eq!(
        (time >> 11, time >> 5 & 0x3f, (time & 0x1f) * 2),
        (13, 45, 30)
    );
    assert_eq!((date >> 9) + 1980, 2026);
    assert_eq!((date >> 5 & 0xf, date & 0x1f), (1, 1));
}

#[test]
fn a_signed_tag_has_the_bytes_git_writes_with_and_without_a_message() {
    // Given a blob and a signature, and the SHAs that git hash-object gives for the tag bytes
    let fx = fixture();
    let blob = fx
        .store
        .view(|tx| Ok(fx.git.write_blob(tx, REPO, b"hello\n")?))
        .unwrap();
    let signed = |message: &str| Tag {
        target: blob,
        target_kind: ObjectKind::Blob,
        name: "v1".to_owned(),
        tagger: Some(alice()),
        message: message.to_owned(),
        gpg_signature: Some(
            "-----BEGIN PGP SIGNATURE-----\nx\n-----END PGP SIGNATURE-----\n".to_owned(),
        ),
    };

    // When tags with an empty message, a blank line and a message are written
    let write = |tag: &Tag| fx.store.view(|tx| Ok(fx.git.write_tag(tx, REPO, tag)?));

    // Then the signature follows the message as it is, right after the blank line for none
    for (message, sha) in [
        ("", "1936875bb1975b1d114f2ce6ed2b3ae6fcf21405"),
        ("\n", "bec4e760e4650d319b9b1e571e17f41295865e9c"),
        ("m\n", "156c1a49ef3a1b2ca68057117b48bbcb88427850"),
    ] {
        assert_eq!(write(&signed(message)).unwrap().to_string(), sha);
    }
}
