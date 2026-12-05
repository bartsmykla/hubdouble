use hubdouble_model::{Requirement, Scope};

use crate::error::AuthError;

/// Every GitHub App permission name: the properties of the `app-permissions` schema in the pinned
/// `OpenAPI` bundle, plus `actions_variables` and `organization_actions_variables`, which GitHub
/// grants and names in `X-Accepted-GitHub-Permissions` but leaves out of that schema, `emails`,
/// the name that GitHub's REST reference gives the schema's `email_addresses`, `watching`, which
/// the REST access data of `spec/github-apps/access.json` asks of a user token for the watched
/// repositories, `repository_creation`, which the access data of the docs names for the two
/// repository create operations, `private_repository_invitations`, which GitHub's access data
/// accepts for every token family on `repos/list-invitations` beside `administration` but leaves
/// out of that schema, and the names of GitHub's REST reference that the schema lacks: `keys`
/// for its `git_ssh_keys`, `git_signing_ssh_public_keys`, `blocking`, `gists`, the account
/// permission that the gist writes ask of a user token, and
/// `installation_repositories` for a change of an installation's repositories.
pub const APP_PERMISSIONS: &[&str] = &[
    "actions",
    "actions_variables",
    "administration",
    "artifact_metadata",
    "attestations",
    "blocking",
    "checks",
    "code_quality",
    "codespaces",
    "contents",
    "custom_properties_for_organizations",
    "dependabot_secrets",
    "deployments",
    "discussions",
    "email_addresses",
    "emails",
    "enterprise_custom_properties_for_organizations",
    "environments",
    "followers",
    "gists",
    "git_signing_ssh_public_keys",
    "git_ssh_keys",
    "gpg_keys",
    "installation_repositories",
    "interaction_limits",
    "issues",
    "keys",
    "members",
    "merge_queues",
    "metadata",
    "organization_actions_variables",
    "organization_administration",
    "organization_announcement_banners",
    "organization_copilot_agent_settings",
    "organization_copilot_requests",
    "organization_copilot_seat_management",
    "organization_custom_org_roles",
    "organization_custom_properties",
    "organization_custom_roles",
    "organization_events",
    "organization_external_properties_for_repos",
    "organization_hooks",
    "organization_packages",
    "organization_personal_access_token_requests",
    "organization_personal_access_tokens",
    "organization_plan",
    "organization_projects",
    "organization_secrets",
    "organization_self_hosted_runners",
    "organization_user_blocking",
    "packages",
    "pages",
    "private_repository_invitations",
    "profile",
    "pull_requests",
    "repository_creation",
    "repository_custom_properties",
    "repository_hooks",
    "repository_projects",
    "secret_scanning_alerts",
    "secrets",
    "security_events",
    "single_file",
    "starring",
    "statuses",
    "vulnerability_alerts",
    "watching",
    "workflows",
];

/// The names of [`APP_PERMISSIONS`] that an App holds for its user access tokens and that an
/// installation never holds: GitHub's installation schema has no such property, and `gists` is
/// an account permission that only a user grants.
pub const USER_TOKEN_PERMISSIONS: &[&str] = &["gists", "installation_repositories"];

/// The App permissions whose reads GitHub serves as public data: the permissions of the
/// repository and org reads that `docs/inventory/rest-permissions.tsv` marks `public_read`. A
/// read whose grants are all of these passes for an anonymous caller, for an installation that
/// does not cover the target and for a user token of an App not installed on it, unless the
/// operation's own `public_read` flag is false ([`crate::authorize_operation`]). Every other
/// read needs that access.
pub const PUBLIC_READ_PERMISSIONS: &[&str] = &[
    "actions",
    "attestations",
    "checks",
    "contents",
    "deployments",
    "issues",
    "members",
    "metadata",
    "organization_projects",
    "pages",
    "pull_requests",
    "repository_advisories",
    "statuses",
];

/// Checks that a registered operation's requirement can deny access: a repository or org
/// requirement names at least one permission and its path names the target the choke point
/// checks, a public requirement names none, and every permission is a GitHub App permission.
/// The registry walk test calls it for every registered operation.
///
/// # Errors
///
/// [`AuthError::NoGrant`], [`AuthError::NoTarget`], [`AuthError::PublicWithGrant`] or
/// [`AuthError::UnknownPermission`].
pub fn check_requirement(path: &str, req: &Requirement) -> Result<(), AuthError> {
    if let Some(g) = req
        .any_of
        .iter()
        .chain(req.all_of)
        .find(|g| !APP_PERMISSIONS.contains(&g.permission))
    {
        return Err(AuthError::UnknownPermission(g.permission));
    }
    let names_target = match req.scope {
        Scope::Repo => {
            path.contains("{owner}") && path.contains("{repo}") || path.contains("{repository_id}")
        }
        Scope::Org => path.contains("{org}"),
        Scope::Public if !req.any_of.is_empty() || !req.all_of.is_empty() => {
            return Err(AuthError::PublicWithGrant);
        }
        Scope::Public | Scope::App | Scope::User | Scope::Installation => return Ok(()),
    };
    if !names_target {
        return Err(AuthError::NoTarget);
    }
    if req.any_of.is_empty() && req.all_of.is_empty() {
        return Err(AuthError::NoGrant);
    }
    Ok(())
}
