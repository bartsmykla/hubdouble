use std::sync::Arc;

use http::HeaderMap;
use hubdouble_model::{
    Account, ApiError, App, Clock, Installation, Repo, RepositorySelection, Requirement, Scope,
    Token, TokenKind,
};
use hubdouble_store::Tx;

/// Who a request acts as, resolved once per request from its `Authorization` header.
#[derive(Debug, Clone, PartialEq)]
pub enum Actor {
    Anonymous,
    /// An App JWT.
    App {
        app: Arc<App>,
    },
    /// An installation token; `bot` is the App's `<slug>[bot]` account.
    Installation {
        token: Arc<Token>,
        installation: Arc<Installation>,
        app: Arc<App>,
        bot: Arc<Account>,
    },
    /// A user (`ghu_`) or personal (`ghp_`) token.
    User {
        token: Arc<Token>,
        user: Arc<Account>,
    },
}

impl Actor {
    /// The account that writes made by this actor name: the user, or the App's bot.
    #[must_use]
    pub fn account(&self) -> Option<&Arc<Account>> {
        match self {
            Actor::Installation { bot, .. } => Some(bot),
            Actor::User { user, .. } => Some(user),
            Actor::Anonymous | Actor::App { .. } => None,
        }
    }

    /// The login the request log shows.
    #[must_use]
    pub fn login(&self) -> Option<&str> {
        match self {
            Actor::App { app } => Some(&app.slug),
            other => other.account().map(|a| a.login.as_str()),
        }
    }

    /// The classic OAuth scopes answered in `X-OAuth-Scopes`, for user and personal tokens.
    #[must_use]
    pub fn oauth_scopes(&self) -> Option<&[String]> {
        match self {
            Actor::User { token, .. } => Some(&token.scopes),
            _ => None,
        }
    }
}

/// What an operation's [`Requirement`] is checked against.
#[derive(Debug, Clone, Copy)]
pub enum Target<'a> {
    None,
    Repo(&'a Arc<Repo>),
    Org(&'a Arc<Account>),
}

/// GitHub's REST refusal, `403`, of a write to an archived repository.
pub const ARCHIVED_REST: &str = "Repository was archived so is read-only.";
/// GitHub's GraphQL refusal, `UNPROCESSABLE`, of a mutation on an archived repository.
pub const ARCHIVED_GRAPHQL: &str = "Repository was archived so is read-only";

/// Refuses a comment on a locked conversation, `403` as GitHub answers it, unless `actor` is a
/// user with write access to `repo`. An installation token is refused whatever it holds.
///
/// # Errors
///
/// The `403` refusal.
pub fn refuse_locked(tx: &Tx, actor: &Actor, repo: &Repo, locked: bool) -> Result<(), ApiError> {
    let writer = match actor {
        Actor::User { user, .. } => {
            crate::repo_role(tx, user.id, repo) >= Some(hubdouble_model::RepoRole::Write)
        }
        _ => false,
    };
    if !locked || writer {
        return Ok(());
    }
    Err(
        ApiError::new(403, "Unable to create comment because issue is locked.")
            .with_docs("https://docs.github.com/articles/locking-conversations/"),
    )
}

/// Resolves the actor of a request.
///
/// # Errors
///
/// `401` for a bad, expired or revoked credential, a refresh token, or an App JWT that breaks
/// a rule of [`crate::verify_app_jwt`]; `403` for a token of a suspended installation. No
/// `Authorization` header is [`Actor::Anonymous`]. The schemes `Bearer` and `token` are accepted.
pub fn authenticate(tx: &Tx, clock: &dyn Clock, headers: &HeaderMap) -> Result<Actor, ApiError> {
    crate::credential::authenticate(tx, clock.now(), headers)
}

/// The choke point: checks `req` against the actor's grant and the target.
///
/// # Errors
///
/// `404` for a repository the actor cannot see, `403` with `X-Accepted-GitHub-Permissions` for a
/// missing permission, `403` with `X-GitHub-SSO: required; url=<base_url>/orgs/<org>/sso` for an
/// org that needs SSO, `base_url` being the store's [`Tx::config`].
pub fn authorize(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    target: Target<'_>,
) -> Result<(), ApiError> {
    crate::check::authorize(tx, actor, req, target, &tx.config().base_url, true)
}

/// [`authorize`] for a REST operation whose `public_read` flag GitHub's permission table gives.
/// With `public_read` false, a read of public data passes only with the grant: an anonymous
/// caller, an installation that does not cover the target and a user token of an App not
/// installed on it are refused, as they are for any other read.
///
/// # Errors
///
/// As [`authorize`].
pub fn authorize_operation(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    target: Target<'_>,
    public_read: bool,
) -> Result<(), ApiError> {
    crate::check::authorize(tx, actor, req, target, &tx.config().base_url, public_read)
}

/// [`authorize_operation`] for an operation whose handler decides the role that a user needs,
/// as a team write that a team maintainer or, for a create, any member may make, and the
/// removal of a repository from a team that a team maintainer may make without admin on the
/// repository. On an org or a repository target the grant, the classic scopes, SSO and, for a
/// repository, that the user sees it are checked, and the user's role is not; every other
/// target is checked as [`authorize_operation`] checks it.
///
/// # Errors
///
/// As [`authorize`].
pub fn authorize_operation_by_handler_role(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    target: Target<'_>,
    public_read: bool,
) -> Result<(), ApiError> {
    let base_url = &tx.config().base_url;
    match (req.scope, target) {
        (Scope::Org, Target::Org(org)) => {
            crate::check::org_grant(tx, actor, req, org, base_url, public_read)
        }
        (Scope::Repo, Target::Repo(repo)) => {
            crate::check::repo_grant(tx, actor, req, repo, base_url, public_read)
        }
        _ => authorize_operation(tx, actor, req, target, public_read),
    }
}

/// Refuses an anonymous caller of a REST operation that needs sign-in, before its target is
/// looked up, as GitHub does. Only a public operation and a read of public data that GitHub
/// serves publicly (`public_read`) pass anonymously. Every other actor passes.
///
/// # Errors
///
/// `401` for [`Actor::Anonymous`] on any other operation, whether its target exists or not.
pub fn require_signed_in(
    actor: &Actor,
    req: &Requirement,
    public_read: bool,
) -> Result<(), ApiError> {
    crate::check::signed_in(actor, req, public_read)
}

/// Whether an old name of `repo` redirects `actor` for an operation that needs `req`: the actor
/// reaches the repository by the operation's own rule, and for a private repository passes the
/// owner org's SSO. The operation's grant is checked at the redirect's target, not here.
///
/// # Errors
///
/// `404` for an actor that does not reach the repository, and the SSO `403` of [`authorize`].
pub fn authorize_redirect(
    tx: &Tx,
    actor: &Actor,
    req: &Requirement,
    repo: &Repo,
) -> Result<(), ApiError> {
    crate::check::redirect(tx, actor, req, repo, &tx.config().base_url)
}

/// The owner org's SSO, as [`authorize`] applies it: a user or personal token on a private
/// repository of an org that enforces SSO passes only after the user's SSO for that org. Every
/// other actor and every public repository pass.
///
/// # Errors
///
/// The SSO `403` of [`authorize`].
pub fn require_sso(tx: &Tx, actor: &Actor, repo: &Repo) -> Result<(), ApiError> {
    crate::check::repo_sso(tx, actor, repo, &tx.config().base_url)
}

/// Whether the actor is an installation that covers the repository, through its account, its
/// repository selection and the token's own repository list, and is not suspended.
#[must_use]
pub fn installation_covers(actor: &Actor, repo: &Repo) -> bool {
    match actor {
        Actor::Installation {
            token,
            installation,
            ..
        } => crate::check::covers(installation, Some(token), repo),
        _ => false,
    }
}

/// Whether the installation's account owns the repository and its repository selection holds
/// it, whatever its suspension and any token's own repository list.
#[must_use]
pub fn installation_selects(installation: &Installation, repo: &Repo) -> bool {
    installation.account_id == repo.owner_id
        && (installation.repository_selection == RepositorySelection::All
            || installation.repo_ids.contains(&repo.id))
}

/// Refuses a token of a family that GitHub's docs do not list for the operation: an installation
/// token where `installation` is false, and a GitHub App user token where `user_to_server` is
/// false. Classic and `OAuth` App tokens and every other actor pass.
///
/// # Errors
///
/// `403` `Resource not accessible by integration`, which GitHub answers to a token family that
/// the operation does not accept.
pub fn accepts_token(
    actor: &Actor,
    installation: bool,
    user_to_server: bool,
) -> Result<(), ApiError> {
    let accepted = match actor {
        Actor::Installation { .. } => installation,
        Actor::User { token, .. } if token.kind == TokenKind::User && token.app_id.is_some() => {
            user_to_server
        }
        _ => true,
    };
    if accepted {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "Resource not accessible by integration",
        ))
    }
}

/// Whether the actor can see the repository, for GraphQL's per-object check. A public
/// repository is visible to everyone; a private or internal one to an installation that covers
/// it and to a user with a role on it whose token reaches it.
#[must_use]
pub fn can_see(tx: &Tx, actor: &Actor, repo: &Repo) -> bool {
    crate::check::can_see(tx, actor, repo)
}
