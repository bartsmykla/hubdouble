use std::collections::HashMap;

use hubdouble_admin::Registrar;
use hubdouble_model::{
    ApiError, Repo, SquashMergeCommitMessage, SquashMergeCommitTitle, Visibility,
};
use hubdouble_store::{Deleted, Table, TxMut};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeCommitTitle {
    PrTitle,
    MergeMessage,
}

impl MergeCommitTitle {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            MergeCommitTitle::PrTitle => "PR_TITLE",
            MergeCommitTitle::MergeMessage => "MERGE_MESSAGE",
        }
    }

    fn from_rest(text: &str) -> Option<MergeCommitTitle> {
        match text {
            "PR_TITLE" => Some(MergeCommitTitle::PrTitle),
            "MERGE_MESSAGE" => Some(MergeCommitTitle::MergeMessage),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MergeCommitMessage {
    PrBody,
    PrTitle,
    Blank,
}

impl MergeCommitMessage {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            MergeCommitMessage::PrBody => "PR_BODY",
            MergeCommitMessage::PrTitle => "PR_TITLE",
            MergeCommitMessage::Blank => "BLANK",
        }
    }

    fn from_rest(text: &str) -> Option<MergeCommitMessage> {
        match text {
            "PR_BODY" => Some(MergeCommitMessage::PrBody),
            "PR_TITLE" => Some(MergeCommitMessage::PrTitle),
            "BLANK" => Some(MergeCommitMessage::Blank),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settings {
    pub(crate) allow_forking: bool,
    pub(crate) web_commit_signoff_required: bool,
    pub(crate) allow_update_branch: bool,
    pub(crate) merge_commit_title: MergeCommitTitle,
    pub(crate) merge_commit_message: MergeCommitMessage,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            allow_forking: true,
            web_commit_signoff_required: false,
            allow_update_branch: false,
            merge_commit_title: MergeCommitTitle::MergeMessage,
            merge_commit_message: MergeCommitMessage::PrTitle,
        }
    }
}

/// The repository settings that the REST API writes and the `Repo` entity does not hold, by
/// repository ID. A repository without a row has GitHub's defaults.
#[derive(Clone, Default)]
pub(crate) struct RepoSettings(HashMap<i64, Settings>);

impl Table for RepoSettings {}

impl RepoSettings {
    pub(crate) fn of(&self, repo_id: i64) -> Settings {
        self.0.get(&repo_id).copied().unwrap_or_default()
    }

    pub(crate) fn holds(&self, repo_id: i64) -> bool {
        self.0.contains_key(&repo_id)
    }
}

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<RepoSettings>().on_delete(forget);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted
        && tx.table::<RepoSettings>().holds(repo.id)
    {
        tx.table_mut::<RepoSettings>().get_mut().0.remove(&repo.id);
    }
    Ok(())
}

pub(crate) fn store(tx: &mut TxMut<'_>, repo_id: i64, settings: Settings) {
    if tx.table::<RepoSettings>().of(repo_id) == settings {
        return;
    }
    let mut table = tx.table_mut::<RepoSettings>();
    if settings == Settings::default() {
        table.get_mut().0.remove(&repo_id);
    } else {
        table.get_mut().0.insert(repo_id, settings);
    }
}

/// The settings that a create and an update both take.
#[derive(Deserialize, Default)]
pub(crate) struct SettingsBody {
    has_issues: Option<bool>,
    has_projects: Option<bool>,
    has_wiki: Option<bool>,
    has_discussions: Option<bool>,
    is_template: Option<bool>,
    allow_squash_merge: Option<bool>,
    allow_merge_commit: Option<bool>,
    allow_rebase_merge: Option<bool>,
    allow_auto_merge: Option<bool>,
    delete_branch_on_merge: Option<bool>,
    allow_update_branch: Option<bool>,
    allow_forking: Option<bool>,
    web_commit_signoff_required: Option<bool>,
    use_squash_pr_title_as_default: Option<bool>,
    squash_merge_commit_title: Option<String>,
    squash_merge_commit_message: Option<String>,
    merge_commit_title: Option<String>,
    merge_commit_message: Option<String>,
}

fn choice<T>(
    field: &str,
    value: Option<&str>,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>, ApiError> {
    value
        .map(|v| {
            parse(v).ok_or_else(|| {
                ApiError::unprocessable(format!(
                    "Invalid request.\n\nInvalid property /{field}: `{v}` is not a possible value."
                ))
            })
        })
        .transpose()
}

fn set<T>(slot: &mut T, value: Option<T>) {
    if let Some(v) = value {
        *slot = v;
    }
}

impl SettingsBody {
    pub(crate) fn deletes_branches(&self) -> bool {
        self.delete_branch_on_merge == Some(true)
    }

    /// Drops the settings that only an update takes.
    pub(crate) fn for_create(&mut self) {
        self.allow_update_branch = None;
        self.allow_forking = None;
        self.web_commit_signoff_required = None;
    }

    fn paired(&self) -> Result<(), ApiError> {
        let pairs = [
            (
                "squash_merge_commit_title",
                &self.squash_merge_commit_title,
                &self.squash_merge_commit_message,
            ),
            (
                "merge_commit_title",
                &self.merge_commit_title,
                &self.merge_commit_message,
            ),
        ];
        match pairs
            .iter()
            .find(|(_, title, message)| title.is_none() && message.is_some())
        {
            Some((title, _, _)) => Err(crate::edit::invalid(title, "missing_field", None)),
            None => Ok(()),
        }
    }

    /// Writes the given settings into `repo` and `settings`.
    ///
    /// # Errors
    ///
    /// `422` for a merge title or message outside GitHub's values, for a message without its
    /// title, and for a body that leaves no merge method allowed.
    pub(crate) fn apply(&self, repo: &mut Repo, settings: &mut Settings) -> Result<(), ApiError> {
        self.paired()?;
        let squash_title = choice(
            "squash_merge_commit_title",
            self.squash_merge_commit_title.as_deref(),
            SquashMergeCommitTitle::from_rest,
        )?;
        let squash_message = choice(
            "squash_merge_commit_message",
            self.squash_merge_commit_message.as_deref(),
            SquashMergeCommitMessage::from_rest,
        )?;
        let merge_title = choice(
            "merge_commit_title",
            self.merge_commit_title.as_deref(),
            MergeCommitTitle::from_rest,
        )?;
        let merge_message = choice(
            "merge_commit_message",
            self.merge_commit_message.as_deref(),
            MergeCommitMessage::from_rest,
        )?;
        set(&mut repo.has_issues, self.has_issues);
        set(&mut repo.has_projects, self.has_projects);
        set(&mut repo.has_wiki, self.has_wiki);
        set(&mut repo.has_discussions, self.has_discussions);
        set(&mut repo.is_template, self.is_template);
        set(&mut repo.allow_squash_merge, self.allow_squash_merge);
        set(&mut repo.allow_merge_commit, self.allow_merge_commit);
        set(&mut repo.allow_rebase_merge, self.allow_rebase_merge);
        let asked = self
            .allow_squash_merge
            .or(self.allow_merge_commit)
            .or(self.allow_rebase_merge);
        if asked.is_some()
            && !(repo.allow_squash_merge || repo.allow_merge_commit || repo.allow_rebase_merge)
        {
            return Err(crate::edit::invalid(
                "merge_commit_allowed",
                "invalid",
                Some("Sorry, you need to allow at least one merge strategy. (no_merge_method)"),
            ));
        }
        set(&mut repo.allow_auto_merge, self.allow_auto_merge);
        set(
            &mut repo.delete_branch_on_merge,
            self.delete_branch_on_merge,
        );
        set(
            &mut repo.squash_merge_commit_title,
            self.use_squash_pr_title_as_default.map(|on| {
                if on {
                    SquashMergeCommitTitle::PrTitle
                } else {
                    SquashMergeCommitTitle::CommitOrPrTitle
                }
            }),
        );
        set(&mut repo.squash_merge_commit_title, squash_title);
        set(&mut repo.squash_merge_commit_message, squash_message);
        set(&mut settings.allow_update_branch, self.allow_update_branch);
        set(
            &mut settings.allow_forking,
            self.allow_forking
                .filter(|_| repo.visibility != Visibility::Public),
        );
        set(
            &mut settings.web_commit_signoff_required,
            self.web_commit_signoff_required,
        );
        set(&mut settings.merge_commit_title, merge_title);
        set(&mut settings.merge_commit_message, merge_message);
        Ok(())
    }
}
