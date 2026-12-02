use std::collections::BTreeMap;

use hubdouble_auth::{Actor, repo_role};
use hubdouble_model::{ApiError, RepoRole};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Entity, Rows, Tx, TxMut};
use serde::{Deserialize, Serialize};

use crate::view::View;

pub type SuitePreferences = Rows<SuitePreference>;

/// A repository's `auto_trigger_checks` settings, one row per repository, by App ID.
pub struct SuitePreference {
    repo_id: i64,
    auto_trigger: BTreeMap<i64, bool>,
}

impl Entity for SuitePreference {
    fn id(&self) -> i64 {
        self.repo_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
}

/// Whether a push makes a suite for `app` in `repo`: on, unless the repository's preferences
/// turned it off.
pub(crate) fn auto_trigger(tx: &Tx, repo: i64, app: i64) -> bool {
    tx.table::<SuitePreferences>()
        .get(repo)
        .and_then(|p| p.auto_trigger.get(&app).copied())
        .unwrap_or(true)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted {
        tx.table_mut::<SuitePreferences>().remove(repo.id);
    }
    Ok(())
}

#[derive(Deserialize, Serialize, Clone, Copy)]
struct AutoTrigger {
    app_id: i64,
    setting: bool,
}

#[derive(Deserialize)]
struct PreferencesInput {
    #[serde(default)]
    auto_trigger_checks: Vec<AutoTrigger>,
}

fn administers(ctx: &Ctx<'_>) -> Result<(), ApiError> {
    let Actor::User { user, .. } = ctx.actor() else {
        return Ok(());
    };
    if repo_role(ctx.tx(), user.id, ctx.repo()?) == Some(RepoRole::Admin) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Must have admin rights to Repository."))
    }
}

/// Merges the given `auto_trigger_checks` into the repository's settings and answers them all,
/// by App ID.
pub fn set(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    administers(ctx)?;
    let input: PreferencesInput = ctx.body()?;
    let repo = ctx.repo()?.id;
    let mut auto_trigger = ctx
        .tx()
        .table::<SuitePreferences>()
        .get(repo)
        .map_or_default(|p| p.auto_trigger.clone());
    for given in input.auto_trigger_checks {
        auto_trigger.insert(given.app_id, given.setting);
    }
    let listed: Vec<AutoTrigger> = auto_trigger
        .iter()
        .map(|(&app_id, &setting)| AutoTrigger { app_id, setting })
        .collect();
    ctx.tx_mut()?
        .table_mut::<SuitePreferences>()
        .replace(SuitePreference {
            repo_id: repo,
            auto_trigger,
        })?;
    let view = View::new(ctx.tx(), ctx.git(), ctx.urls(), ctx.repo()?)?;
    Reply::json(&serde_json::json!({
        "preferences": { "auto_trigger_checks": listed },
        "repository": view.repository(),
    }))
}
