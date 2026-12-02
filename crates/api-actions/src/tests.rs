use hubdouble_model::{
    Account, AccountKind, Environment, Repo, SquashMergeCommitMessage, SquashMergeCommitTitle,
    Timestamp, Visibility as RepoVisibility, node_id,
};
use hubdouble_store::{Accounts, Deleted, Environments, Repos, Store, StoreBuilder, Tx};

use crate::configuration::{Entries, Entry, EntryValue, Owner, Visibility, forget};

const ORG: i64 = 1;
const OTHER_ORG: i64 = 2;
const REPO: i64 = 10;
const OTHER_REPO: i64 = 11;
const STAGING: i64 = 20;
const QA: i64 = 21;

fn account(id: i64, login: &str) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.to_owned(),
        kind: AccountKind::Organization,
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
        visibility: RepoVisibility::Private,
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

fn environment(id: i64, repo_id: i64, name: &str) -> Environment {
    Environment {
        id,
        node_id: node_id::entity(node_id::ENVIRONMENT, id),
        repo_id,
        name: name.to_owned(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn entry(id: i64, owner: Owner, variable: bool, selected: Vec<i64>) -> Entry {
    let visibility = matches!(owner, Owner::Org(_)).then_some(Visibility::Selected);
    Entry {
        id,
        owner,
        variable,
        visibility,
        selected,
        value: EntryValue {
            name: format!("ENTRY_{id}"),
            value: variable.then(|| "x".to_owned()),
            created_at: Timestamp::SEED,
            updated_at: Timestamp::SEED,
        },
    }
}

fn store() -> Store {
    let mut builder = StoreBuilder::new();
    builder.register_table::<Entries>().on_delete(forget);
    let store = builder.build();
    store
        .update(|tx| {
            tx.table_mut::<Accounts>().insert(account(ORG, "acme"))?;
            tx.table_mut::<Accounts>()
                .insert(account(OTHER_ORG, "other"))?;
            tx.table_mut::<Repos>().insert(repo(REPO, ORG, "public"))?;
            tx.table_mut::<Repos>()
                .insert(repo(OTHER_REPO, OTHER_ORG, "kept"))?;
            tx.table_mut::<Environments>()
                .insert(environment(STAGING, REPO, "staging"))?;
            tx.table_mut::<Environments>()
                .insert(environment(QA, OTHER_REPO, "qa"))?;
            let entries = [
                entry(100, Owner::Repo(REPO), true, Vec::new()),
                entry(101, Owner::Repo(REPO), false, Vec::new()),
                entry(102, Owner::environment(REPO, "Staging"), true, Vec::new()),
                entry(103, Owner::Org(ORG), true, vec![REPO]),
                entry(104, Owner::Repo(OTHER_REPO), true, Vec::new()),
                entry(105, Owner::environment(OTHER_REPO, "qa"), true, Vec::new()),
                entry(106, Owner::Org(OTHER_ORG), true, vec![OTHER_REPO]),
            ];
            for e in entries {
                tx.table_mut::<Entries>().insert(e)?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("fill the store: {e}"));
    store
}

fn kept(tx: &Tx) -> Vec<(i64, Vec<i64>)> {
    tx.table::<Entries>()
        .iter()
        .map(|e| (e.id, e.selected.clone()))
        .collect()
}

#[test]
fn deleting_an_environment_drops_only_its_entries() {
    // Given entries of two environments and their repositories
    let store = store();

    // When one environment is deleted
    let left = store
        .update(|tx| {
            let staging = tx
                .table::<Environments>()
                .get(STAGING)
                .cloned()
                .unwrap_or_else(|| panic!("no staging"));
            tx.delete(&Deleted::Environment(staging))?;
            Ok(kept(tx))
        })
        .unwrap_or_else(|e| panic!("delete the environment: {e}"));

    // Then only its variable is gone
    let ids: Vec<i64> = left.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [100, 101, 103, 104, 105, 106]);
}

#[test]
fn deleting_a_repository_drops_its_entries_its_environments_and_its_selections() {
    // Given entries of a repository, of its environment, and an org variable that selects it
    let store = store();

    // When the repository is deleted
    let left = store
        .update(|tx| {
            let repo = tx
                .table::<Repos>()
                .get(REPO)
                .cloned()
                .unwrap_or_else(|| panic!("no repository"));
            tx.delete(&Deleted::Repo(repo))?;
            Ok(kept(tx))
        })
        .unwrap_or_else(|e| panic!("delete the repository: {e}"));

    // Then its secret, its variable and its environment's variable are gone, and the org
    // variable no longer selects it
    assert_eq!(
        left,
        [
            (103, Vec::new()),
            (104, Vec::new()),
            (105, Vec::new()),
            (106, vec![OTHER_REPO]),
        ]
    );
}

#[test]
fn deleting_an_organization_leaves_no_entry_of_it_or_its_repositories() {
    // Given entries of an organization, its repository and the repository's environment
    let store = store();

    // When the organization is deleted
    let left = store
        .update(|tx| {
            let org = tx
                .table::<Accounts>()
                .get(ORG)
                .cloned()
                .unwrap_or_else(|| panic!("no organization"));
            tx.delete(&Deleted::Account(org))?;
            Ok(kept(tx))
        })
        .unwrap_or_else(|e| panic!("delete the organization: {e}"));

    // Then only the other organization's entries are kept
    let ids: Vec<i64> = left.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, [104, 105, 106]);
}
