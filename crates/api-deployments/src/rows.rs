use std::sync::Arc;

use hubdouble_model::node_id::{self, Part};
use hubdouble_model::{ApiError, Timestamp};
use hubdouble_store::{Apps, Deleted, Entity, Repos, Rows, TxMut};
use serde_json::Value;

pub(crate) const DEPLOYMENT: &str = "DE";
pub(crate) const DEPLOYMENT_STATUS: &str = "DES";
const PROTECTION_RULE: &str = "GA";
pub(crate) const BRANCH_POLICY: &str = "GateBranchPolicy";

pub(crate) fn rule_node_id(repo_id: i64, id: i64) -> String {
    node_id::encode(
        PROTECTION_RULE,
        &[Part::Int(0), Part::Int(repo_id), Part::Int(id)],
    )
}

pub(crate) type Deployments = Rows<Deployment>;
pub(crate) type DeploymentStatuses = Rows<DeploymentStatus>;
pub(crate) type Protections = Rows<Protection>;
pub(crate) type BranchPatterns = Rows<BranchPattern>;
pub(crate) type CustomRules = Rows<CustomRule>;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Deployment {
    pub(crate) id: i64,
    pub(crate) node_id: String,
    pub(crate) repo_id: i64,
    pub(crate) sha: String,
    pub(crate) reference: String,
    pub(crate) task: String,
    pub(crate) payload: Value,
    pub(crate) original_environment: String,
    pub(crate) environment: String,
    pub(crate) description: Option<String>,
    pub(crate) creator_id: i64,
    pub(crate) app_id: Option<i64>,
    pub(crate) transient_environment: bool,
    pub(crate) production_environment: bool,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
}

impl Entity for Deployment {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Error,
    Failure,
    Inactive,
    InProgress,
    Queued,
    Pending,
    Success,
    Waiting,
}

impl State {
    pub(crate) const ALL: [State; 7] = [
        State::Error,
        State::Failure,
        State::Inactive,
        State::InProgress,
        State::Queued,
        State::Pending,
        State::Success,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            State::Error => "error",
            State::Failure => "failure",
            State::Inactive => "inactive",
            State::InProgress => "in_progress",
            State::Queued => "queued",
            State::Pending => "pending",
            State::Success => "success",
            State::Waiting => "waiting",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<State> {
        State::ALL.into_iter().find(|s| s.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeploymentStatus {
    pub(crate) id: i64,
    pub(crate) node_id: String,
    pub(crate) repo_id: i64,
    pub(crate) deployment_id: i64,
    pub(crate) state: State,
    pub(crate) creator_id: i64,
    pub(crate) app_id: Option<i64>,
    pub(crate) description: String,
    pub(crate) environment: String,
    pub(crate) target_url: String,
    pub(crate) log_url: String,
    pub(crate) environment_url: String,
    pub(crate) created_at: Timestamp,
}

impl Entity for DeploymentStatus {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.deployment_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reviewer {
    User(i64),
    Team(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequiredReviewers {
    pub(crate) rule_id: i64,
    pub(crate) prevent_self_review: bool,
    pub(crate) reviewers: Vec<Reviewer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WaitTimer {
    pub(crate) rule_id: i64,
    pub(crate) minutes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BranchPolicy {
    pub(crate) rule_id: i64,
    pub(crate) protected_branches: bool,
    pub(crate) custom_branch_policies: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Protection {
    pub(crate) environment_id: i64,
    pub(crate) repo_id: i64,
    pub(crate) can_admins_bypass: bool,
    pub(crate) wait_timer: Option<WaitTimer>,
    pub(crate) reviewers: Option<RequiredReviewers>,
    pub(crate) branch_policy: Option<BranchPolicy>,
}

impl Entity for Protection {
    fn id(&self) -> i64 {
        self.environment_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefKind {
    Branch,
    Tag,
}

impl RefKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RefKind::Branch => "branch",
            RefKind::Tag => "tag",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<RefKind> {
        [RefKind::Branch, RefKind::Tag]
            .into_iter()
            .find(|k| k.as_str() == text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BranchPattern {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) environment_id: i64,
    pub(crate) name: String,
    pub(crate) kind: RefKind,
}

impl Entity for BranchPattern {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.environment_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CustomRule {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) environment_id: i64,
    pub(crate) app_id: i64,
    pub(crate) installation_id: i64,
}

impl Entity for CustomRule {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.environment_id)
    }
}

pub(crate) fn latest(
    statuses: &DeploymentStatuses,
    deployment: i64,
) -> Option<&Arc<DeploymentStatus>> {
    statuses.children(deployment).next_back()
}

fn drop_reviewer(tx: &mut TxMut<'_>, gone: Reviewer) -> Result<(), ApiError> {
    let holding: Vec<Arc<Protection>> = tx
        .table::<Protections>()
        .iter()
        .filter(|p| {
            p.reviewers
                .as_ref()
                .is_some_and(|r| r.reviewers.contains(&gone))
        })
        .cloned()
        .collect();
    for protection in holding {
        let mut protection = Protection::clone(&protection);
        if let Some(rule) = protection.reviewers.as_mut() {
            rule.reviewers.retain(|r| *r != gone);
        }
        if protection
            .reviewers
            .as_ref()
            .is_some_and(|r| r.reviewers.is_empty())
        {
            protection.reviewers = None;
        }
        tx.table_mut::<Protections>().replace(protection)?;
    }
    Ok(())
}

pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    match deleted {
        Deleted::Repo(repo) => {
            tx.table_mut::<DeploymentStatuses>().remove_in_repo(repo.id);
            tx.table_mut::<Deployments>().remove_in_repo(repo.id);
            tx.table_mut::<Protections>().remove_in_repo(repo.id);
            tx.table_mut::<BranchPatterns>().remove_in_repo(repo.id);
            tx.table_mut::<CustomRules>().remove_in_repo(repo.id);
            Ok(())
        }
        Deleted::Environment(environment) => {
            tx.table_mut::<Protections>().remove(environment.id);
            tx.table_mut::<BranchPatterns>()
                .remove_children(environment.id);
            tx.table_mut::<CustomRules>()
                .remove_children(environment.id);
            Ok(())
        }
        Deleted::Team(team) => drop_reviewer(tx, Reviewer::Team(team.id)),
        Deleted::Account(account) => {
            let apps: Vec<i64> = tx
                .table::<Apps>()
                .iter()
                .filter(|a| a.owner_id == account.id)
                .map(|a| a.id)
                .collect();
            if !apps.is_empty() {
                tx.table_mut::<CustomRules>()
                    .remove_where(|r| apps.contains(&r.app_id));
            }
            drop_reviewer(tx, Reviewer::User(account.id))
        }
        Deleted::Installation(installation) => {
            let id = installation.id;
            let rules = tx.table::<CustomRules>();
            let doomed: Vec<i64> = tx
                .table::<Repos>()
                .children(installation.account_id)
                .flat_map(|repo| rules.in_repo(repo.id))
                .filter(|r| r.installation_id == id)
                .map(|r| r.id)
                .collect();
            tx.table_mut::<CustomRules>().remove_all(doomed);
            Ok(())
        }
    }
}
