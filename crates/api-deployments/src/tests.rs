use hubdouble_model::ApiError;
use hubdouble_store::{Deleted, Environments, Repos, Tx};
use hubdouble_testkit::{TestServer, fixture};
use serde_json::json;

use crate::rows::{
    BranchPolicy, DeploymentStatuses, Deployments, Protection, Protections, RequiredReviewers,
    Reviewer,
};

const REPO: i64 = fixture::PUBLIC_REPO_ID;
const OTHER_REPO: i64 = fixture::PRIVATE_REPO_ID;

fn deployment(repository: &str, environment: &str) -> serde_json::Value {
    json!({"kind": "deployment", "repository": repository, "ref": "main",
        "creator": fixture::ALICE, "environment": environment,
        "statuses": [{"state": "success"}]})
}

async fn start() -> TestServer {
    let server = TestServer::builder()
        .register(crate::register)
        .fixture()
        .entry(deployment("acme/public", "staging"))
        .entry(deployment("acme/public", "qa"))
        .entry(deployment("acme/private", "staging"))
        .start()
        .await;
    server
        .server
        .services()
        .store
        .update(|tx| {
            let environments: Vec<(i64, i64)> = tx
                .table::<Environments>()
                .iter()
                .map(|e| (e.id, e.repo_id))
                .collect();
            for (environment_id, repo_id) in environments {
                let rule_id = tx.next_id();
                tx.table_mut::<Protections>().insert(Protection {
                    environment_id,
                    repo_id,
                    can_admins_bypass: true,
                    wait_timer: None,
                    reviewers: Some(RequiredReviewers {
                        rule_id,
                        prevent_self_review: false,
                        reviewers: vec![Reviewer::User(fixture::BOB_ID)],
                    }),
                    branch_policy: Some(BranchPolicy {
                        rule_id: rule_id + 1,
                        protected_branches: true,
                        custom_branch_policies: false,
                    }),
                })?;
                tx.next_id();
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("protect the environments: {e}"));
    server
}

fn rows(tx: &Tx, repo: i64) -> [usize; 3] {
    [
        tx.table::<Deployments>().in_repo(repo).count(),
        tx.table::<DeploymentStatuses>().in_repo(repo).count(),
        tx.table::<Protections>().in_repo(repo).count(),
    ]
}

#[tokio::test]
async fn deleting_a_repository_drops_its_deployments_statuses_and_protection() {
    // Given two repositories with deployments, statuses and protected environments
    let server = start().await;
    let store = &server.server.services().store;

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

#[tokio::test]
async fn deleting_an_environment_drops_its_protection_and_keeps_its_deployments() {
    // Given a repository with two protected environments
    let server = start().await;
    let store = &server.server.services().store;

    // When one environment is deleted
    let (after, kept) = store
        .update(|tx| {
            let environments = tx.table::<Environments>();
            let staging = environments
                .by_name(REPO, "staging")
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            let qa = environments
                .by_name(REPO, "qa")
                .map(|e| e.id)
                .ok_or_else(ApiError::not_found)?;
            let id = staging.id;
            tx.delete(&Deleted::Environment(staging))?;
            let protections = tx.table::<Protections>();
            Ok((
                (protections.get(id).is_some(), rows(tx, REPO)),
                protections.get(qa).is_some(),
            ))
        })
        .unwrap_or_else(|e| panic!("delete the environment: {e}"));

    // Then its protection is gone, and the deployments and the other environment's protection stay
    assert_eq!(after, (false, [2, 2, 1]));
    assert!(kept);
}

#[tokio::test]
async fn deleting_a_reviewer_drops_it_from_every_environment() {
    // Given environments whose only reviewer is bob
    let server = start().await;
    let store = &server.server.services().store;

    // When bob's account is deleted
    let left = store
        .update(|tx| {
            let bob = tx
                .table::<hubdouble_store::Accounts>()
                .get(fixture::BOB_ID)
                .cloned()
                .ok_or_else(ApiError::not_found)?;
            tx.delete(&Deleted::Account(bob))?;
            Ok(tx
                .table::<Protections>()
                .iter()
                .filter(|p| p.reviewers.is_some())
                .count())
        })
        .unwrap_or_else(|e| panic!("delete the reviewer: {e}"));

    // Then no environment keeps a reviewers rule
    assert_eq!(left, 0);
}
