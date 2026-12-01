use std::sync::Arc;

use hubdouble_admin::clear_repository_properties;
use hubdouble_auth::repo_role;
use hubdouble_git::{Git, ObjectId};
use hubdouble_model::{
    AccountKind, ApiError, Enforcement, FieldError, Repo, Ruleset, RulesetSource, RulesetTarget,
    Timestamp, Visibility,
};
use hubdouble_render::{OrganizationSimple, SimpleUser, Urls};
use hubdouble_store::{Accounts, Deleted, RepoRedirects, Repos, Rulesets, Tx, TxMut};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use crate::settings::{self, RepoSettings, SettingsBody};

/// One edit of a repository, as the REST update and the admin route both ask for it.
#[derive(Default)]
pub(crate) struct Edit {
    pub(crate) name: Option<String>,
    pub(crate) owner: Option<String>,
    pub(crate) description: Text,
    pub(crate) homepage: Text,
    pub(crate) default_branch: Option<String>,
    pub(crate) topics: Option<Vec<String>>,
    pub(crate) archived: Option<bool>,
    pub(crate) visibility: Option<Visibility>,
    pub(crate) private: Option<bool>,
    pub(crate) settings: SettingsBody,
}

/// A text setting of an edit: left as it is, or set to a text or to none.
#[derive(Default)]
pub(crate) enum Text {
    #[default]
    Keep,
    Set(Option<String>),
}

impl Text {
    fn write(self, slot: &mut Option<String>) -> bool {
        match self {
            Text::Set(new) if new != *slot => {
                *slot = new;
                true
            }
            Text::Keep | Text::Set(_) => false,
        }
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Text, D::Error> {
        Option::<String>::deserialize(d).map(|text| Text::Set(text.filter(|t| !t.is_empty())))
    }
}

pub(crate) fn invalid(field: &str, code: &str, message: Option<&str>) -> ApiError {
    ApiError::unprocessable("Validation Failed").with_error(field_error(field, code, message))
}

pub(crate) fn field_error(field: &str, code: &str, message: Option<&str>) -> FieldError {
    FieldError {
        resource: "Repository".to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message: message.map(str::to_owned),
        value: None,
    }
}

pub(crate) const NAME_TAKEN: &str = "name already exists on this account";

/// The name GitHub gives a repository asked for as `name`: each run of characters outside
/// ASCII letters, digits, `-`, `_` and `.` becomes one `-`, and a trailing `.git` is dropped.
pub(crate) fn clean_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut replaced = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
            replaced = false;
        } else if !replaced {
            out.push('-');
            replaced = true;
        }
    }
    match out.strip_suffix(".git") {
        Some(stem) => stem.to_owned(),
        None => out,
    }
}

/// A [`clean_name`] that GitHub takes.
///
/// # Errors
///
/// `422` on `name` for a name that stays invalid.
pub(crate) fn valid_name(name: &str) -> Result<String, ApiError> {
    let name = clean_name(name);
    if Repo::valid_name(&name) {
        Ok(name)
    } else {
        Err(invalid("name", "custom", Some("name is invalid")))
    }
}

fn from(v: impl serde::Serialize) -> Value {
    json!({ "from": v })
}

fn changes_of(changes: Value) -> Map<String, Value> {
    Map::from_iter([("changes".to_owned(), changes)])
}

fn new_owner(tx: &Tx, login: &str, current: i64) -> Result<Option<i64>, ApiError> {
    let to = tx
        .table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Bot)
        .ok_or_else(|| ApiError::unprocessable(format!("no account {login}")))?;
    Ok((to.id != current).then_some(to.id))
}

/// The `visibility` of a request body.
///
/// # Errors
///
/// `422` for a value outside `public`, `private` and `internal`.
pub(crate) fn named_visibility(named: Option<&str>) -> Result<Option<Visibility>, ApiError> {
    named
        .map(|v| {
            Visibility::from_rest(v).ok_or_else(|| {
                ApiError::unprocessable(format!(
                    "Invalid request.\n\nInvalid property /visibility: `{v}` is not a possible value."
                ))
            })
        })
        .transpose()
}

/// The visibility that `visibility` and `private` ask for, `visibility` first.
pub(crate) fn asked_visibility(
    named: Option<Visibility>,
    private: Option<bool>,
) -> Option<Visibility> {
    match (named, private) {
        (Some(v), _) => Some(v),
        (None, Some(true)) => Some(Visibility::Private),
        (None, Some(false)) => Some(Visibility::Public),
        (None, None) => None,
    }
}

fn visibility(
    named: Option<Visibility>,
    private: Option<bool>,
    old: &Repo,
) -> Result<Option<Visibility>, ApiError> {
    let visibility = match asked_visibility(named, private) {
        Some(Visibility::Private) if named.is_none() && old.is_private() => None,
        other => other,
    };
    if old.fork_of.is_some() && visibility.is_some_and(|v| v != old.visibility) {
        return Err(invalid("visibility", "invalid", None));
    }
    Ok(visibility)
}

fn edit_default_branch(
    tx: &Tx,
    git: &Git,
    repo: &mut Repo,
    branch: Option<String>,
    edited: &mut Map<String, Value>,
) -> Result<Option<ObjectId>, ApiError> {
    let Some(name) = branch.filter(|name| *name != repo.default_branch) else {
        return Ok(None);
    };
    let target = git
        .resolve_ref(tx, repo.id, &format!("refs/heads/{name}"))
        .map_err(|_| {
            invalid(
                "default_branch",
                "invalid",
                Some(&format!(
                    "The branch {name} was not found. Please push that ref first or create it via the Git Data API."
                )),
            )
        })?;
    edited.insert("default_branch".to_owned(), from(&repo.default_branch));
    repo.default_branch = name;
    Ok(Some(target))
}

fn edit_texts(old: &Repo, new: &mut Repo, e: &mut Edit, edited: &mut Map<String, Value>) {
    if std::mem::take(&mut e.description).write(&mut new.description) {
        edited.insert("description".to_owned(), from(&old.description));
    }
    if std::mem::take(&mut e.homepage).write(&mut new.homepage) {
        edited.insert("homepage".to_owned(), from(&old.homepage));
    }
    if let Some(t) = e.topics.take().filter(|t| *t != old.topics) {
        edited.insert("topics".to_owned(), from(&old.topics));
        new.topics = t;
    }
}

/// Applies `e` to `old` as `sender` and sends the `repository` events of each change.
///
/// # Errors
///
/// `422` for a name that is invalid or taken, a default branch that does not exist, an unknown
/// new owner or visibility, and a visibility change of a fork.
pub(crate) fn change(
    tx: &mut TxMut<'_>,
    git: &Git,
    now: Timestamp,
    old: &Arc<Repo>,
    mut e: Edit,
    sender: i64,
    refresh_workflows: bool,
) -> Result<Repo, ApiError> {
    let mut new = Repo::clone(old);
    let mut edited = Map::new();
    edit_texts(old, &mut new, &mut e, &mut edited);
    let branch_target =
        edit_default_branch(tx, git, &mut new, e.default_branch.take(), &mut edited)?;
    let renamed = e.name.take().filter(|n| *n != old.name);
    if let Some(n) = &renamed {
        if !Repo::valid_name(n) {
            return Err(invalid("name", "custom", Some("name is invalid")));
        }
        new.name.clone_from(n);
    }
    let previous_owner = crate::owner(tx, old)?.clone();
    let transferred = match e.owner.take() {
        Some(login) => new_owner(tx, &login, old.owner_id)?,
        None => None,
    };
    if let Some(to) = transferred {
        new.owner_id = to;
        clear_repository_properties(tx, old.id);
    }
    if (renamed.is_some() || transferred.is_some())
        && tx
            .table::<Repos>()
            .by_name(new.owner_id, &new.name)
            .is_some_and(|other| other.id != old.id)
    {
        return Err(invalid("name", "custom", Some(NAME_TAKEN)));
    }
    if let Some(v) = visibility(e.visibility, e.private, old)? {
        new.visibility = v;
    }
    if let Some(a) = e.archived {
        new.archived = a;
    }
    let mut kept = tx.table::<RepoSettings>().of(old.id);
    if new.visibility == Visibility::Public {
        kept.allow_forking = true;
    }
    e.settings.apply(&mut new, &mut kept)?;
    settings::store(tx, old.id, kept);
    new.updated_at = now;
    tx.table_mut::<Repos>().replace(new.clone())?;
    if renamed.is_some() || transferred.is_some() {
        let owner = crate::owner(tx, &new)?.login.clone();
        let mut redirects = tx.table_mut::<RepoRedirects>();
        let redirects = redirects.get_mut();
        redirects.moved(&previous_owner.login, &old.name, old.id);
        redirects.claim(&owner, &new.name);
    }
    if let Some(target) = branch_target.filter(|_| refresh_workflows) {
        hubdouble_api_actions::refresh_default_branch(tx, git, old, target)?;
    }
    let id = old.id;
    if !edited.is_empty() {
        let changes = Map::from_iter([("changes".to_owned(), Value::Object(edited))]);
        crate::emit(tx, "repository", "edited", id, sender, changes);
    }
    if renamed.is_some() {
        let changes = json!({ "repository": { "name": from(&old.name) } });
        crate::emit(tx, "repository", "renamed", id, sender, changes_of(changes));
    }
    if transferred.is_some() {
        let urls = Urls::new(tx.config(), "");
        let from = if previous_owner.kind == AccountKind::Organization {
            json!({ "organization": OrganizationSimple::new(&urls, &previous_owner) })
        } else {
            json!({ "user": SimpleUser::new(&urls, &previous_owner) })
        };
        let changes = json!({ "owner": { "from": from } });
        crate::emit(
            tx,
            "repository",
            "transferred",
            id,
            sender,
            changes_of(changes),
        );
    }
    if new.archived != old.archived {
        let action = if new.archived {
            "archived"
        } else {
            "unarchived"
        };
        crate::emit(tx, "repository", action, id, sender, Map::new());
        if !new.archived {
            hubdouble_api_pulls::unarchived(tx, git, id, sender)?;
        }
    }
    change_visibility(tx, git, old.visibility, &new)?;
    if new.visibility != old.visibility {
        emit_visibility(tx, new.visibility, id, sender);
    }
    Ok(new)
}

fn change_visibility(
    tx: &mut TxMut<'_>,
    git: &Git,
    from: Visibility,
    root: &Repo,
) -> Result<(), ApiError> {
    if from != Visibility::Public && root.visibility == Visibility::Public {
        disable_push_rulesets(tx, root.id)?;
    }
    match (from, root.visibility) {
        (from, to) if from == to => Ok(()),
        (_, Visibility::Internal) => internalize_forks(tx, root),
        (Visibility::Internal, Visibility::Private) => {
            git.split_network(tx, root.id)?;
            privatize_forks(tx, root)
        }
        _ => git.split_network(tx, root.id),
    }
}

fn network_forks(tx: &TxMut<'_>, root: &Repo) -> Vec<i64> {
    let repos = tx.table::<Repos>();
    repos
        .iter()
        .filter(|r| r.id != root.id && repos.root(r.id) == root.id)
        .map(|r| r.id)
        .collect()
}

fn user_owned(tx: &TxMut<'_>, repo: &Repo) -> bool {
    tx.table::<Accounts>()
        .get(repo.owner_id)
        .is_some_and(|a| a.kind == AccountKind::User)
}

fn internalize_forks(tx: &mut TxMut<'_>, root: &Repo) -> Result<(), ApiError> {
    for id in network_forks(tx, root) {
        let Some(fork) = tx.table::<Repos>().get(id).cloned() else {
            continue;
        };
        let visibility = if user_owned(tx, &fork) {
            Visibility::Private
        } else {
            Visibility::Internal
        };
        if fork.visibility != visibility {
            let mut changed = Repo::clone(&fork);
            changed.visibility = visibility;
            tx.table_mut::<Repos>().replace(changed)?;
        }
    }
    Ok(())
}

fn disable_push_rulesets(tx: &mut TxMut<'_>, repo: i64) -> Result<(), ApiError> {
    let push: Vec<Ruleset> = tx
        .table::<Rulesets>()
        .in_repo(repo)
        .filter(|r| {
            r.source_type == RulesetSource::Repository
                && r.target == RulesetTarget::Push
                && r.enforcement != Enforcement::Disabled
        })
        .map(|r| Ruleset::clone(r))
        .collect();
    for mut ruleset in push {
        ruleset.enforcement = Enforcement::Disabled;
        tx.table_mut::<Rulesets>().replace(ruleset)?;
    }
    Ok(())
}

fn privatize_forks(tx: &mut TxMut<'_>, root: &Repo) -> Result<(), ApiError> {
    for id in network_forks(tx, root) {
        let Some(fork) = tx.table::<Repos>().get(id).cloned() else {
            continue;
        };
        if user_owned(tx, &fork) && repo_role(tx, fork.owner_id, root).is_none() {
            let children: Vec<Arc<Repo>> = tx
                .table::<Repos>()
                .iter()
                .filter(|r| r.fork_of == Some(fork.id))
                .cloned()
                .collect();
            for child in children {
                let mut adopted = Repo::clone(&child);
                adopted.fork_of = fork.fork_of;
                tx.table_mut::<Repos>().replace(adopted)?;
            }
            tx.delete(&Deleted::Repo(fork))?;
        } else if fork.visibility != Visibility::Private {
            let mut private = Repo::clone(&fork);
            private.visibility = Visibility::Private;
            tx.table_mut::<Repos>().replace(private)?;
        }
    }
    Ok(())
}

fn emit_visibility(tx: &mut TxMut<'_>, to: Visibility, id: i64, sender: i64) {
    match to {
        Visibility::Private => {
            crate::emit(tx, "repository", "privatized", id, sender, Map::new());
        }
        Visibility::Public => {
            crate::emit(tx, "repository", "publicized", id, sender, Map::new());
            crate::emit(tx, "public", None, id, sender, Map::new());
        }
        Visibility::Internal => {}
    }
}
