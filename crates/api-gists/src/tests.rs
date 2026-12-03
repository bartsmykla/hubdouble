use std::sync::Arc;

use hubdouble_model::{Account, AccountKind, ApiError, Timestamp, node_id};
use hubdouble_store::{Deleted, Store, StoreBuilder};
use serde_json::json;

use crate::gists::{NewGist, edit, insert, new_files};
use crate::rows::{Files, GistStars, Gists, Revisions, changes, forget};
use crate::stars;

const ALICE: i64 = 1;
const BOB: i64 = 2;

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

fn store() -> Store {
    let mut builder = StoreBuilder::new();
    builder
        .register_table::<Gists>()
        .register_table::<Revisions>()
        .register_table::<GistStars>();
    builder.build()
}

fn files(entries: &[(&str, &str)]) -> Files {
    new_files(entries.iter().map(|(n, c)| (*n, Some(*c))))
        .unwrap_or_else(|e| panic!("{}", e.status))
}

fn gist(owner_id: i64, entries: &[(&str, &str)]) -> NewGist {
    NewGist {
        owner_id,
        public: true,
        description: None,
        files: files(entries),
        at: Timestamp::SEED,
    }
}

#[test]
fn a_deleted_user_leaves_no_gist_revision_or_star_and_the_others_stay() -> Result<(), ApiError> {
    // Given a gist of alice and one of bob, each starred by both
    let store = store();
    let (alices, bobs) = store.update(|tx| {
        let a = insert(tx, None, gist(ALICE, &[("a.txt", "a")]))?.id;
        let b = insert(tx, None, gist(BOB, &[("b.txt", "b")]))?.id;
        for (g, u) in [(a, ALICE), (a, BOB), (b, ALICE), (b, BOB)] {
            stars::add(tx, g, u, Timestamp::SEED)?;
        }
        Ok((a, b))
    })?;

    // When alice is deleted
    store.update(|tx| forget(tx, &Deleted::Account(Arc::new(account(ALICE, "alice")))))?;

    // Then only bob's gist, its revision and bob's star of it are left
    store.view(|tx| {
        let gists: Vec<i64> = tx.table::<Gists>().iter().map(|g| g.id).collect();
        assert_eq!(gists, [bobs]);
        assert_eq!(tx.table::<Revisions>().children(alices).count(), 0);
        assert_eq!(tx.table::<Revisions>().children(bobs).count(), 1);
        let stars: Vec<(i64, i64)> = tx
            .table::<GistStars>()
            .iter()
            .map(|s| (s.gist_id, s.user_id))
            .collect();
        assert_eq!(stars, [(bobs, BOB)]);
        Ok(())
    })
}

#[test]
fn a_new_gist_skips_a_generated_id_that_a_seeded_gist_holds() -> Result<(), ApiError> {
    // Given a seeded gist with the ID that the row after its own gist and revision rows makes
    let store = store();
    let n = store.update(|tx| Ok(tx.next_id()))?;
    let taken = crate::rows::gist_key(n + 3);
    store.update(|tx| insert(tx, Some(taken.clone()), gist(ALICE, &[("a.txt", "a")])))?;

    // When a gist without a given ID is created
    let created = store.update(|tx| insert(tx, None, gist(BOB, &[("b.txt", "b")])))?;

    // Then it takes the ID of the next row instead
    assert_eq!(created.key, crate::rows::gist_key(n + 4));
    Ok(())
}

#[test]
fn the_same_seed_gives_the_same_ids_and_versions_on_two_stores() -> Result<(), ApiError> {
    // Given two fresh stores
    let make = || {
        store().update(|tx| {
            let g = insert(tx, None, gist(ALICE, &[("hello.rb", "puts 1\n")]))?;
            let r = tx
                .table::<Revisions>()
                .children(g.id)
                .next_back()
                .map(|r| r.version.clone());
            Ok((g.key.clone(), g.node_id.clone(), r))
        })
    };

    // When each stores the same gist
    let (first, second) = (make()?, make()?);

    // Then the gist ID, node ID and version match, and the ID has GitHub's 32 hex digits
    assert_eq!(first, second);
    assert_eq!(first.0.len(), 32);
    assert!(first.1.starts_with("G_"));
    assert_eq!(first.2.as_ref().map(String::len), Some(40));
    Ok(())
}

#[test]
fn a_blob_id_is_the_git_blob_id_of_the_content() {
    // Given a file with content "x" and an empty content, as a live raw_url names the git blob
    // of a file (gh api gists/6cad326836d38bd3a7ae, 2026-12-02)
    let stored = files(&[("e", "x")]);

    // Then their blob IDs are those that `git hash-object` gives
    assert_eq!(
        crate::rows::File::new("").blob,
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    );
    assert_eq!(
        stored.get("e").map(|f| f.blob.as_str()),
        Some("c1b0730e0133447badcfd47fd144e254807b06e1")
    );
}

#[test]
fn an_update_changes_renames_and_deletes_files_and_counts_lines() -> Result<(), ApiError> {
    // Given a gist with three files
    let before = files(&[("a.txt", "1\n2\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);

    // When an update changes a line of a, renames b, deletes c with null and adds d
    let change = json!({
        "a.txt": {"content": "1\n3\n"},
        "b.txt": {"filename": "renamed.txt"},
        "c.txt": null,
        "d.txt": {"content": "d\ne\n"},
    });
    let after = edit(&before, change.as_object().ok_or_else(ApiError::not_found)?)?;

    // Then the files are a, d and renamed, and the rename counts no line
    let names: Vec<&str> = after.keys().map(String::as_str).collect();
    assert_eq!(names, ["a.txt", "d.txt", "renamed.txt"]);
    assert_eq!(changes(&before, &after), (3, 2));
    Ok(())
}

#[test]
fn an_update_that_leaves_no_file_is_refused() {
    // Given a gist with one file
    let kept = files(&[("a.txt", "a")]);

    // When an update blanks it
    let change = json!({"a.txt": {"content": "  "}});
    let refused = change.as_object().map(|c| edit(&kept, c));

    // Then it answers 422
    assert_eq!(refused.and_then(Result::err).map(|e| e.status), Some(422));
}

#[test]
fn a_rename_onto_a_deleted_name_passes_in_either_order() -> Result<(), ApiError> {
    // Given a gist with a and b
    let before = files(&[("a.txt", "a\n"), ("b.txt", "b\n")]);

    // When one update renames a onto b and deletes b, and another renames b onto a and
    // deletes a
    let forward = json!({"a.txt": {"filename": "b.txt"}, "b.txt": null});
    let backward = json!({"a.txt": null, "b.txt": {"filename": "a.txt"}});
    let forward = edit(
        &before,
        forward.as_object().ok_or_else(ApiError::not_found)?,
    )?;
    let backward = edit(
        &before,
        backward.as_object().ok_or_else(ApiError::not_found)?,
    )?;

    // Then each leaves one file with the content that moved
    let content = |f: &Files, name: &str| f.get(name).map(|f| f.content.to_string());
    assert_eq!(forward.len(), 1);
    assert_eq!(content(&forward, "b.txt").as_deref(), Some("a\n"));
    assert_eq!(backward.len(), 1);
    assert_eq!(content(&backward, "a.txt").as_deref(), Some("b\n"));
    Ok(())
}

#[test]
fn a_file_field_of_another_type_is_refused_and_deletes_nothing() {
    // Given a gist with a and b
    let before = files(&[("a.txt", "a"), ("b.txt", "b")]);

    // When an update sends a number as content, an array as a file, and a rename onto a kept
    // name
    let refusals: Vec<Option<u16>> = [
        json!({"a.txt": {"content": 42}}),
        json!({"a.txt": {"filename": false}}),
        json!({"a.txt": []}),
        json!({"a.txt": {"filename": "b.txt"}}),
    ]
    .iter()
    .map(|c| {
        c.as_object()
            .and_then(|c| edit(&before, c).err())
            .map(|e| e.status)
    })
    .collect();

    // Then each answers 422
    assert_eq!(refusals, [Some(422); 4]);
}

#[test]
fn a_file_name_with_a_slash_is_refused() {
    // Given a create with a nested path and a gist with a.txt
    let created = new_files([("dir/a.txt", Some("a"))])
        .err()
        .map(|e| e.status);
    let before = files(&[("a.txt", "a")]);

    // When an update renames a.txt into a directory
    let change = json!({"a.txt": {"filename": "dir/a.txt"}});
    let renamed = change
        .as_object()
        .and_then(|c| edit(&before, c).err())
        .map(|e| e.status);

    // Then both answer 422, as gist file names are flat
    assert_eq!((created, renamed), (Some(422), Some(422)));
}

#[test]
fn deleting_a_file_that_the_gist_does_not_hold_is_refused() {
    // Given a gist with keep.txt
    let before = files(&[("keep.txt", "keep")]);

    // When an update changes keep.txt and deletes missing.txt, with null or an empty object
    let refusals: Vec<Option<u16>> = [
        json!({"missing.txt": null, "keep.txt": {"content": "changed"}}),
        json!({"missing.txt": {}, "keep.txt": {"content": "changed"}}),
        json!({"missing.txt": {"filename": "renamed.txt"}, "keep.txt": {"content": "changed"}}),
    ]
    .iter()
    .map(|c| {
        c.as_object()
            .and_then(|c| edit(&before, c).err())
            .map(|e| e.status)
    })
    .collect();

    // Then each answers 422, as live GitHub answers a deletion of a file it does not hold
    assert_eq!(refusals, [Some(422); 3]);
}

#[test]
fn a_null_filename_keeps_the_file_and_its_name() -> Result<(), ApiError> {
    // Given a gist with a and b
    let before = files(&[("a.txt", "a"), ("b.txt", "b")]);

    // When an update names a with a null filename and no content
    let change = json!({"a.txt": {"filename": null}});
    let after = edit(&before, change.as_object().ok_or_else(ApiError::not_found)?)?;

    // Then a stays as it was, since the object holds filename, and only an object without
    // content and filename deletes the file
    assert_eq!(after, before);
    Ok(())
}

#[test]
fn a_file_without_a_name_takes_a_free_gistfile_name() {
    // Given a create with an unnamed file beside a file named gistfile1.txt
    let files = files(&[("", "unnamed"), ("gistfile1.txt", "named")]);

    // Then both are kept, and the unnamed one takes the next free name
    let content = |name: &str| files.get(name).map(|f| f.content.to_string());
    assert_eq!(files.len(), 2);
    assert_eq!(content("gistfile1.txt").as_deref(), Some("named"));
    assert_eq!(content("gistfile2.txt").as_deref(), Some("unnamed"));
}

#[test]
fn an_update_names_a_file_without_a_name_as_a_create_does() -> Result<(), ApiError> {
    // Given a gist with gistfile1.txt and a.txt
    let before = files(&[("gistfile1.txt", "one"), ("a.txt", "a")]);

    // When an update adds a file under an empty name and renames a.txt to an empty name
    let change = json!({"": {"content": "new"}, "a.txt": {"filename": ""}});
    let after = edit(&before, change.as_object().ok_or_else(ApiError::not_found)?)?;

    // Then no file has an empty name, and both take free gistfile names
    let names: Vec<&str> = after.keys().map(String::as_str).collect();
    assert_eq!(names, ["gistfile1.txt", "gistfile2.txt", "gistfile3.txt"]);
    Ok(())
}
