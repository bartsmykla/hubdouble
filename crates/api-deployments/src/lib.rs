use hubdouble_admin::Registrar;
use hubdouble_model::{Grant, Requirement, Scope};

mod deployments;
mod environments;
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

/// Registers what this crate owns: the tables, REST operations, deletion subscriber and seed
/// kind of deployments, their statuses and environments.
pub fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<rows::Deployments>()
        .register_table::<rows::DeploymentStatuses>()
        .register_table::<rows::Protections>()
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
    seed::register(r.admin);
}
