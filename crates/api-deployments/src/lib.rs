use hubdouble_admin::Registrar;
use hubdouble_model::{Grant, Requirement, Scope};
use hubdouble_rest::Registry;

mod branch_policies;
mod deployments;
mod environments;
mod protection_rules;
mod rows;
mod seed;
mod statuses;
#[cfg(test)]
mod tests;
mod view;

const fn repo(grants: &'static [Grant], scopes: &'static [&'static str]) -> Requirement {
    Requirement {
        any_of: grants,
        all_of: &[],
        scope: Scope::Repo,
        scopes,
    }
}

const DEPLOYMENTS_READ: Requirement = repo(&[Grant::read("deployments")], &[]);
const DEPLOYMENTS_WRITE: Requirement =
    repo(&[Grant::write("deployments")], &["repo", "repo_deployment"]);
const ENVIRONMENTS_READ: Requirement = repo(&[Grant::read("actions")], &[]);
const ENVIRONMENTS_WRITE: Requirement = repo(&[Grant::write("administration")], &["repo"]);
const INTEGRATIONS_READ: Requirement = repo(&[Grant::read("administration")], &[]);

/// Registers what this crate owns: the tables, REST operations, deletion subscriber and seed
/// kind of deployments, their statuses and environments, and the deployment branch policies and
/// custom deployment protection rules of an environment.
pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<rows::Deployments>()
        .register_table::<rows::DeploymentStatuses>()
        .register_table::<rows::Protections>()
        .register_table::<rows::BranchPatterns>()
        .register_table::<rows::CustomRules>()
        .on_delete(rows::forget);
    let rest = &mut *r.rest;
    rest.handle(
        "repos/list-deployments",
        DEPLOYMENTS_READ,
        deployments::list,
    );
    rest.handle(
        "repos/create-deployment",
        DEPLOYMENTS_WRITE,
        deployments::create,
    );
    rest.handle("repos/get-deployment", DEPLOYMENTS_READ, deployments::get);
    rest.handle(
        "repos/delete-deployment",
        DEPLOYMENTS_WRITE,
        deployments::delete,
    );
    rest.handle(
        "repos/list-deployment-statuses",
        DEPLOYMENTS_READ,
        statuses::list,
    );
    rest.handle(
        "repos/create-deployment-status",
        DEPLOYMENTS_WRITE,
        statuses::create,
    );
    rest.handle(
        "repos/get-deployment-status",
        DEPLOYMENTS_READ,
        statuses::get,
    );
    rest.handle(
        "repos/get-all-environments",
        ENVIRONMENTS_READ,
        environments::list,
    );
    rest.handle(
        "repos/get-environment",
        ENVIRONMENTS_READ,
        environments::get,
    );
    rest.handle(
        "repos/create-or-update-environment",
        ENVIRONMENTS_WRITE,
        environments::put,
    );
    rest.handle(
        "repos/delete-an-environment",
        ENVIRONMENTS_WRITE,
        environments::delete,
    );
    environment_rules(rest);
    seed::register(r.admin);
}

fn environment_rules(rest: &mut Registry) {
    rest.handle(
        "repos/list-deployment-branch-policies",
        ENVIRONMENTS_READ,
        branch_policies::list,
    );
    rest.handle(
        "repos/create-deployment-branch-policy",
        ENVIRONMENTS_WRITE,
        branch_policies::create,
    );
    rest.handle(
        "repos/get-deployment-branch-policy",
        ENVIRONMENTS_READ,
        branch_policies::get,
    );
    rest.handle(
        "repos/update-deployment-branch-policy",
        ENVIRONMENTS_WRITE,
        branch_policies::update,
    );
    rest.handle(
        "repos/delete-deployment-branch-policy",
        ENVIRONMENTS_WRITE,
        branch_policies::delete,
    );
    rest.handle(
        "repos/get-all-deployment-protection-rules",
        ENVIRONMENTS_READ,
        protection_rules::list,
    );
    rest.handle(
        "repos/create-deployment-protection-rule",
        ENVIRONMENTS_WRITE,
        protection_rules::create,
    );
    rest.handle(
        "repos/list-custom-deployment-rule-integrations",
        INTEGRATIONS_READ,
        protection_rules::integrations,
    );
    rest.handle(
        "repos/get-custom-deployment-protection-rule",
        ENVIRONMENTS_READ,
        protection_rules::get,
    );
    rest.handle(
        "repos/disable-deployment-protection-rule",
        ENVIRONMENTS_WRITE,
        protection_rules::disable,
    );
}
