use hubdouble_model::{
    Account, AccountKind, ApiError, Environment, Repo, SquashMergeCommitMessage,
    SquashMergeCommitTitle, Team, TeamPrivacy, Timestamp, Visibility, node_id,
};
use hubdouble_store::{Accounts, Deleted, Environments, Repos, Store, StoreBuilder, Teams, Tx};
use serde_json::json;

use crate::rows::{
    BranchPolicy, DEPLOYMENT, DEPLOYMENT_STATUS, Deployment, DeploymentStatus, DeploymentStatuses,
    Deployments, Protection, Protections, RequiredReviewers, Reviewer, State, forget,
};

const OWNER: i64 = 1;
const BOB: i64 = 2;
const REPO: i64 = 10;
const OTHER_REPO: i64 = 11;
const TEAM: i64 = 20;
const STAGING: i64 = 30;
const QA: i64 = 31;
const OTHER_STAGING: i64 = 32;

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
        .on_delete(forget);
    let store = builder.build();
    store
        .update(|tx| {
            let mut accounts = tx.table_mut::<Accounts>();
            accounts.insert(account(OWNER, "acme", AccountKind::Organization))?;
            accounts.insert(account(BOB, "bob", AccountKind::User))?;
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

fn rows(tx: &Tx, repo: i64) -> [usize; 3] {
    [
        tx.table::<Deployments>().in_repo(repo).count(),
        tx.table::<DeploymentStatuses>().in_repo(repo).count(),
        tx.table::<Protections>().in_repo(repo).count(),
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
    // Given two repositories with deployments, statuses and protected environments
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
    assert_eq!(before, [2, 2, 2]);
    assert_eq!(after, [0, 0, 0]);
    assert_eq!(other, [1, 1, 1]);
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

    // Then its protection is gone, and the deployments and the other environment's protection stay
    assert!(gone);
    assert!(kept);
    assert_eq!(left, [2, 2, 1]);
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
