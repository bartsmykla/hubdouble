use std::collections::BTreeMap;

use hubdouble_model::{
    Account, AccountKind, ApiError, App, Environment, Installation, Repo, RepositorySelection,
    SquashMergeCommitMessage, SquashMergeCommitTitle, Team, TeamPrivacy, Timestamp, Visibility,
    node_id,
};
use hubdouble_store::{
    Accounts, Apps, Deleted, Environments, Installations, Repos, Store, StoreBuilder, Teams, Tx,
};
use serde_json::json;

use crate::rows::{
    BranchPattern, BranchPatterns, BranchPolicy, CustomRule, CustomRules, DEPLOYMENT,
    DEPLOYMENT_STATUS, Deployment, DeploymentStatus, DeploymentStatuses, Deployments, Protection,
    Protections, RefKind, RequiredReviewers, Reviewer, State, forget,
};

const OWNER: i64 = 1;
const BOB: i64 = 2;
const REPO: i64 = 10;
const OTHER_REPO: i64 = 11;
const TEAM: i64 = 20;
const STAGING: i64 = 30;
const QA: i64 = 31;
const OTHER_STAGING: i64 = 32;
const VENDOR: i64 = 3;
const GATE_APP: i64 = 50;
const GATE_BOT: i64 = 51;
const OWN_APP: i64 = 52;
const OWN_BOT: i64 = 53;

fn account(id: i64, login: &str, kind: AccountKind) -> Account {
    Account {
        id,
        node_id: node_id::entity(node_id::USER, id),
        login: login.to_owned(),
        kind,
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

fn repo(id: i64, name: &str) -> Repo {
    Repo {
        id,
        node_id: node_id::entity(node_id::REPOSITORY, id),
        owner_id: OWNER,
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

fn team() -> Team {
    Team {
        id: TEAM,
        node_id: node_id::entity(node_id::TEAM, TEAM),
        org_id: OWNER,
        name: "deployers".to_owned(),
        slug: "deployers".to_owned(),
        description: None,
        privacy: TeamPrivacy::Closed,
        notifications_enabled: true,
        parent_id: None,
        members: Vec::new(),
        repos: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn app(id: i64, bot_id: i64, owner_id: i64, slug: &str) -> App {
    App {
        id,
        node_id: node_id::entity(node_id::APP, id),
        slug: slug.to_owned(),
        name: slug.to_owned(),
        owner_id,
        bot_id,
        description: None,
        external_url: String::new(),
        client_id: format!("Iv1.{slug}"),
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

fn deployment(id: i64, repo_id: i64, environment: &str) -> Deployment {
    Deployment {
        id,
        node_id: node_id::entity(DEPLOYMENT, id),
        repo_id,
        sha: "0".repeat(40),
        reference: "main".to_owned(),
        task: "deploy".to_owned(),
        payload: json!({}),
        original_environment: environment.to_owned(),
        environment: environment.to_owned(),
        description: None,
        creator_id: BOB,
        app_id: None,
        transient_environment: false,
        production_environment: false,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn status(id: i64, repo_id: i64, deployment_id: i64) -> DeploymentStatus {
    DeploymentStatus {
        id,
        node_id: node_id::entity(DEPLOYMENT_STATUS, id),
        repo_id,
        deployment_id,
        state: State::Success,
        creator_id: BOB,
        app_id: None,
        description: String::new(),
        environment: "staging".to_owned(),
        target_url: String::new(),
        log_url: String::new(),
        environment_url: String::new(),
        created_at: Timestamp::SEED,
    }
}

fn protection(environment_id: i64, repo_id: i64, reviewers: Vec<Reviewer>) -> Protection {
    Protection {
        environment_id,
        repo_id,
        can_admins_bypass: true,
        wait_timer: None,
        reviewers: Some(RequiredReviewers {
            rule_id: environment_id + 100,
            prevent_self_review: false,
            reviewers,
        }),
        branch_policy: Some(BranchPolicy {
            rule_id: environment_id + 200,
            protected_branches: true,
            custom_branch_policies: false,
        }),
    }
}

fn store() -> Store {
    let mut builder = StoreBuilder::new();
    builder
        .register_table::<Deployments>()
        .register_table::<DeploymentStatuses>()
        .register_table::<Protections>()
        .register_table::<BranchPatterns>()
        .register_table::<CustomRules>()
        .on_delete(forget);
    let store = builder.build();
    store
        .update(|tx| {
            let mut accounts = tx.table_mut::<Accounts>();
            accounts.insert(account(OWNER, "acme", AccountKind::Organization))?;
            accounts.insert(account(BOB, "bob", AccountKind::User))?;
            accounts.insert(account(VENDOR, "vendor", AccountKind::User))?;
            accounts.insert(account(GATE_BOT, "gate[bot]", AccountKind::Bot))?;
            accounts.insert(account(OWN_BOT, "own-gate[bot]", AccountKind::Bot))?;
            let mut apps = tx.table_mut::<Apps>();
            apps.insert(app(GATE_APP, GATE_BOT, VENDOR, "gate"))?;
            apps.insert(app(OWN_APP, OWN_BOT, OWNER, "own-gate"))?;
            tx.table_mut::<Teams>().insert(team())?;
            tx.table_mut::<Repos>().insert(repo(REPO, "public"))?;
            tx.table_mut::<Repos>().insert(repo(OTHER_REPO, "other"))?;
            let environments = [
                (STAGING, REPO, "staging", Reviewer::User(BOB)),
                (QA, REPO, "qa", Reviewer::Team(TEAM)),
                (OTHER_STAGING, OTHER_REPO, "staging", Reviewer::User(BOB)),
            ];
            for (id, repo_id, name, reviewer) in environments {
                tx.table_mut::<Environments>()
                    .insert(environment(id, repo_id, name))?;
                tx.table_mut::<Protections>()
                    .insert(protection(id, repo_id, vec![reviewer]))?;
                tx.table_mut::<BranchPatterns>().insert(BranchPattern {
                    id: id + 300,
                    repo_id,
                    environment_id: id,
                    name: "main".to_owned(),
                    kind: RefKind::Branch,
                })?;
                for (rule, app_id) in [(400, GATE_APP), (500, OWN_APP)] {
                    tx.table_mut::<CustomRules>().insert(CustomRule {
                        id: id + rule,
                        repo_id,
                        environment_id: id,
                        app_id,
                        installation_id: app_id + 1000,
                    })?;
                }
            }
            for (id, repo_id, name) in [
                (40, REPO, "staging"),
                (41, REPO, "qa"),
                (42, OTHER_REPO, "staging"),
            ] {
                tx.table_mut::<Deployments>()
                    .insert(deployment(id, repo_id, name))?;
                tx.table_mut::<DeploymentStatuses>()
                    .insert(status(id + 10, repo_id, id))?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("fill the store: {e}"));
    store
}

fn rows(tx: &Tx, repo: i64) -> [usize; 5] {
    [
        tx.table::<Deployments>().in_repo(repo).count(),
        tx.table::<DeploymentStatuses>().in_repo(repo).count(),
        tx.table::<Protections>().in_repo(repo).count(),
        tx.table::<BranchPatterns>().in_repo(repo).count(),
        tx.table::<CustomRules>().in_repo(repo).count(),
    ]
}

fn with_reviewers(tx: &Tx) -> Vec<i64> {
    tx.table::<Protections>()
        .iter()
        .filter(|p| p.reviewers.is_some())
        .map(|p| p.environment_id)
        .collect()
}

#[test]
fn deleting_a_repository_drops_its_deployments_statuses_and_protection() {
    // Given two repositories with deployments, statuses and protected environments that hold branch patterns and custom rules
    let store = store();

    // When one repository is deleted
    let (before, after, other) = store
        .update(|tx| {
            let before = rows(tx, REPO);
            let repo = tx
                .table::<Repos>()
                .get(REPO)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Repo(repo))?;
            Ok((before, rows(tx, REPO), rows(tx, OTHER_REPO)))
        })
        .unwrap_or_else(|e| panic!("delete the repository: {e}"));

    // Then none of its rows is left, and the other repository keeps its own
    assert_eq!(before, [2, 2, 2, 2, 4]);
    assert_eq!(after, [0, 0, 0, 0, 0]);
    assert_eq!(other, [1, 1, 1, 1, 2]);
}

#[test]
fn deleting_an_environment_drops_its_protection_and_keeps_its_deployments() {
    // Given a repository with two protected environments
    let store = store();

    // When one environment is deleted
    let (gone, kept, left) = store
        .update(|tx| {
            let staging = tx
                .table::<Environments>()
                .get(STAGING)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Environment(staging))?;
            let protections = tx.table::<Protections>();
            Ok((
                protections.get(STAGING).is_none(),
                protections.get(QA).is_some(),
                rows(tx, REPO),
            ))
        })
        .unwrap_or_else(|e| panic!("delete the environment: {e}"));

    // Then its protection, patterns and custom rules are gone, and the deployments and the other environment's rows stay
    assert!(gone);
    assert!(kept);
    assert_eq!(left, [2, 2, 1, 1, 2]);
}

#[test]
fn deleting_the_owner_of_an_app_drops_the_custom_rules_of_that_app() {
    // Given three environments, each with the rule of a vendor's App and of the organization's own App
    let store = store();

    // When the vendor's account is deleted
    let left = store
        .update(|tx| {
            let vendor = tx
                .table::<Accounts>()
                .get(VENDOR)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Account(vendor))?;
            Ok(tx
                .table::<CustomRules>()
                .iter()
                .map(|r| r.app_id)
                .collect::<Vec<_>>())
        })
        .unwrap_or_else(|e| panic!("delete the vendor: {e}"));

    // Then only the rules of the other App are left
    assert_eq!(left, [OWN_APP, OWN_APP, OWN_APP]);
}

fn gate_installation() -> Installation {
    Installation {
        id: GATE_APP + 1000,
        node_id: node_id::entity(node_id::INSTALLATION, GATE_APP + 1000),
        app_id: GATE_APP,
        account_id: OWNER,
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

#[test]
fn uninstalling_an_app_drops_the_custom_rules_of_that_installation() {
    // Given three environments, each with the rule of a vendor's App and of the organization's own App
    let store = store();

    // When the installation of the vendor's App is deleted
    let left = store
        .update(|tx| {
            let installation = tx
                .table_mut::<Installations>()
                .insert(gate_installation())?;
            tx.delete(&Deleted::Installation(installation))?;
            Ok(tx
                .table::<CustomRules>()
                .iter()
                .map(|r| r.app_id)
                .collect::<Vec<_>>())
        })
        .unwrap_or_else(|e| panic!("delete the installation: {e}"));

    // Then only the rules of the other App are left
    assert_eq!(left, [OWN_APP, OWN_APP, OWN_APP]);
}

#[test]
fn uninstalling_an_app_drops_its_rules_of_a_repository_moved_to_another_owner() {
    // Given the rules of a vendor's App, and one of the repositories moved to bob since
    let store = store();

    // When the installation of the vendor's App on the first owner is deleted
    let left = store
        .update(|tx| {
            let moved = tx.table::<Repos>().get(OTHER_REPO).map(|r| Repo::clone(r));
            let moved = moved.unwrap_or_else(|| panic!("the other repository"));
            tx.table_mut::<Repos>().replace(Repo {
                owner_id: BOB,
                ..moved
            })?;
            let installation = tx
                .table_mut::<Installations>()
                .insert(gate_installation())?;
            tx.delete(&Deleted::Installation(installation))?;
            Ok(tx
                .table::<CustomRules>()
                .iter()
                .map(|r| (r.repo_id, r.app_id))
                .collect::<Vec<_>>())
        })
        .unwrap_or_else(|e| panic!("delete the installation: {e}"));

    // Then its rule of the moved repository goes too
    assert!(left.iter().all(|(_, app)| *app == OWN_APP), "{left:?}");
    assert!(left.contains(&(OTHER_REPO, OWN_APP)), "{left:?}");
}

#[test]
fn deleting_a_reviewer_drops_it_from_every_environment() {
    // Given two environments whose only reviewer is bob, and one whose only reviewer is a team
    let store = store();

    // When bob's account is deleted, and then the team
    let (without_bob, without_team) = store
        .update(|tx| {
            let bob = tx
                .table::<Accounts>()
                .get(BOB)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Account(bob))?;
            let without_bob = with_reviewers(tx);
            let team = tx
                .table::<Teams>()
                .get(TEAM)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Team(team))?;
            Ok((without_bob, with_reviewers(tx)))
        })
        .unwrap_or_else(|e| panic!("delete the reviewers: {e}"));

    // Then each deletion leaves only the environments of the reviewers that remain
    assert_eq!(without_bob, [QA]);
    assert_eq!(without_team, Vec::<i64>::new());
}
