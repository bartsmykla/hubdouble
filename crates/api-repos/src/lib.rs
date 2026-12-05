mod activity;
mod admin;
mod codeowners;
mod collaborators;
mod deploy_keys;
mod edit;
mod graphql;
mod hooks;
mod invitations;
mod languages;
mod listings;
mod markdown;
mod release_assets;
mod release_notes;
mod release_writes;
mod releases;
mod repos;
mod rules;
mod settings;
mod topics;
mod write;

use std::sync::Arc;

use hubdouble_admin::Registrar;
use hubdouble_auth::Actor;
use hubdouble_model::{Account, AccountKind, ApiError, Event, Grant, Repo, Requirement, Scope};
use hubdouble_store::{Accounts, Tx, TxMut};

pub use admin::DeletedRepos;
pub use listings::version_order;

/// GitHub's `short_description_html` of the release `body` of `owner/repo` at `tag`, with `web`
/// as the web host, and whether it was cut, when no account, issue, commit or repository that
/// the body names exists.
#[must_use]
pub fn release_short_description(
    body: &str,
    web: &str,
    owner: &str,
    repo: &str,
    tag: &str,
) -> (String, bool) {
    let place = markdown::Place {
        web,
        owner,
        repo,
        tag,
    };
    markdown::short_description(body, &place, &markdown::Unknown)
}

/// The number of rows that this crate's tables and the webhook table hold for the repository
/// `repo_id`: its settings, languages, branch activities, latest release marks, release asset
/// removals and webhooks. A deleted repository has none.
#[must_use]
pub fn kept_rows(tx: &Tx, repo_id: i64) -> usize {
    usize::from(tx.table::<settings::RepoSettings>().holds(repo_id))
        + tx.table::<release_writes::LatestReleases>().rows(repo_id)
        + tx.table::<releases::AssetRemovals>().rows(repo_id)
        + usize::from(tx.table::<languages::RepoLanguages>().holds(repo_id))
        + tx.table::<activity::Activities>().count_in_repo(repo_id)
        + tx.table::<hubdouble_hooks::Hooks>()
            .children(repo_id)
            .filter(|h| h.owner == hubdouble_hooks::HookOwner::Repo(repo_id))
            .count()
}

/// Registers what this crate owns: tables, REST operations, GraphQL fields, ref subscribers, seed kinds
/// and admin routes.
pub fn register(r: &mut Registrar<'_>) {
    activity::register(r);
    settings::register(r);
    repos::register(r);
    write::register(r);
    topics::register(r);
    languages::register(r);
    listings::register(r);
    codeowners::register(r);
    rules::register(r);
    releases::register(r);
    release_writes::register(r);
    release_assets::register(r);
    release_notes::register(r);
    hooks::register(r);
    invitations::register(r);
    collaborators::register(r);
    deploy_keys::register(r);
    graphql::register(r);
    admin::register(r);
}

const METADATA: Requirement = Requirement {
    any_of: &[Grant::read("metadata")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

const CONTENTS: Requirement = Requirement {
    any_of: &[Grant::read("contents")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

fn owner<'t>(tx: &'t Tx, repo: &Repo) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .get(repo.owner_id)
        .ok_or_else(|| ApiError::internal("the repository has no owner"))
}

fn lacks_sso(tx: &Tx, actor: &Actor, account: &Account) -> bool {
    match actor {
        Actor::User { user, .. } => {
            account.kind == AccountKind::Organization
                && account.sso_enforced
                && !hubdouble_auth::has_sso(tx, user.id, account.id)
        }
        _ => false,
    }
}

fn require_org_sso(tx: &Tx, actor: &Actor, repo: &Repo) -> Result<(), ApiError> {
    let owner = tx.table::<Accounts>().get(repo.owner_id);
    match owner {
        Some(org) if lacks_sso(tx, actor, org) => Err(ApiError::forbidden(
            "Resource protected by organization SAML enforcement. You must grant your OAuth token access to this organization.",
        )
        .with_header(
            "X-GitHub-SSO",
            format!("required; url={}/orgs/{}/sso", tx.config().base_url, org.login),
        )),
        _ => Ok(()),
    }
}

fn full_name(tx: &Tx, repo: &Repo) -> Result<String, ApiError> {
    Ok(format!("{}/{}", owner(tx, repo)?.login, repo.name))
}

fn emit(
    tx: &mut TxMut<'_>,
    name: &'static str,
    action: impl Into<Option<&'static str>>,
    repo_id: i64,
    sender_id: i64,
    payload: serde_json::Map<String, serde_json::Value>,
) {
    hubdouble_hooks::emit(
        tx,
        Event {
            name,
            action: action.into(),
            repo_id: Some(repo_id),
            org_id: None,
            sender_id,
            app_id: None,
            installation_id: None,
            payload,
        },
    );
}
