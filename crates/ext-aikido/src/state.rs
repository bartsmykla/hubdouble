use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use foldhash::fast::FixedState;
use hubdouble_ext::ExtState;

use crate::error::AikidoError;
use crate::model::{CodeRepo, Issue, IssueGroup, IssuedToken, OAuthClient};

#[derive(Clone, Default)]
pub(crate) struct AikidoState {
    pub clients: BTreeMap<String, Arc<OAuthClient>>,
    pub tokens: HashMap<String, Arc<IssuedToken>, FixedState>,
    pub repos: BTreeMap<i64, Arc<CodeRepo>>,
    pub groups: BTreeMap<i64, Arc<IssueGroup>>,
    pub groups_by_repo: HashMap<i64, BTreeSet<i64>, FixedState>,
    pub issues: BTreeMap<i64, Arc<Issue>>,
    pub issues_by_repo: HashMap<i64, BTreeSet<i64>, FixedState>,
    pub issues_by_group: HashMap<i64, BTreeSet<i64>, FixedState>,
    pub repo_seq: i64,
    pub group_seq: i64,
    pub issue_seq: i64,
    pub token_seq: i64,
}

impl ExtState for AikidoState {
    fn restore_from(&mut self, seeded: &Self) {
        let kept_repo_seq = self.repo_seq.max(seeded.repo_seq);
        let kept_group_seq = self.group_seq.max(seeded.group_seq);
        let kept_issue_seq = self.issue_seq.max(seeded.issue_seq);
        let kept_token_seq = self.token_seq.max(seeded.token_seq);
        let kept_tokens: Vec<(String, Arc<IssuedToken>)> = self
            .tokens
            .iter()
            .filter(|(_, t)| {
                t.owner_seeded && !t.revoked && seeded.clients.contains_key(&t.client_id)
            })
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        *self = seeded.clone();
        for (k, v) in kept_tokens {
            self.tokens.entry(k).or_insert(v);
        }
        self.repo_seq = kept_repo_seq;
        self.group_seq = kept_group_seq;
        self.issue_seq = kept_issue_seq;
        self.token_seq = kept_token_seq;
    }
}

impl AikidoState {
    pub(crate) fn next_repo_id(&mut self) -> Result<i64, AikidoError> {
        next_seq(&mut self.repo_seq)
    }

    pub(crate) fn next_group_id(&mut self) -> Result<i64, AikidoError> {
        next_seq(&mut self.group_seq)
    }

    pub(crate) fn next_issue_id(&mut self) -> Result<i64, AikidoError> {
        next_seq(&mut self.issue_seq)
    }

    pub(crate) fn next_token_seq(&mut self) -> Result<i64, AikidoError> {
        next_seq(&mut self.token_seq)
    }

    pub(crate) fn insert_client(&mut self, client: OAuthClient) -> Result<(), AikidoError> {
        if self.clients.contains_key(&client.client_id) {
            return Err(AikidoError::Conflict("oauth client"));
        }
        self.clients
            .insert(client.client_id.clone(), Arc::new(client));
        Ok(())
    }

    pub(crate) fn insert_token(&mut self, token: IssuedToken) -> Result<(), AikidoError> {
        if self.tokens.contains_key(&token.token) {
            return Err(AikidoError::Conflict("oauth token"));
        }
        self.tokens.insert(token.token.clone(), Arc::new(token));
        Ok(())
    }

    pub(crate) fn insert_repo(&mut self, repo: CodeRepo) -> Result<Arc<CodeRepo>, AikidoError> {
        if self.repos.contains_key(&repo.id) {
            return Err(AikidoError::Conflict("code repo"));
        }
        self.repo_seq = self.repo_seq.max(repo.id);
        let arc = Arc::new(repo);
        self.repos.insert(arc.id, Arc::clone(&arc));
        Ok(arc)
    }

    pub(crate) fn replace_repo(&mut self, repo: CodeRepo) -> Result<Arc<CodeRepo>, AikidoError> {
        if !self.repos.contains_key(&repo.id) {
            return Err(AikidoError::NotFound("code repo"));
        }
        let arc = Arc::new(repo);
        self.repos.insert(arc.id, Arc::clone(&arc));
        Ok(arc)
    }

    pub(crate) fn delete_repo(&mut self, id: i64) -> Result<(), AikidoError> {
        if self.repos.remove(&id).is_none() {
            return Err(AikidoError::NotFound("code repo"));
        }
        if let Some(group_ids) = self.groups_by_repo.remove(&id) {
            for group_id in group_ids {
                self.groups.remove(&group_id);
                if let Some(issue_ids) = self.issues_by_group.remove(&group_id) {
                    for issue_id in issue_ids {
                        self.issues.remove(&issue_id);
                    }
                }
            }
        }
        if let Some(issue_ids) = self.issues_by_repo.remove(&id) {
            for issue_id in issue_ids {
                if let Some(issue) = self.issues.remove(&issue_id)
                    && let Some(by_group) = self.issues_by_group.get_mut(&issue.group_id)
                {
                    by_group.remove(&issue_id);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn insert_group(
        &mut self,
        group: IssueGroup,
    ) -> Result<Arc<IssueGroup>, AikidoError> {
        if !self.repos.contains_key(&group.code_repo_id) {
            return Err(AikidoError::Invalid(format!(
                "code_repo_id {} does not exist",
                group.code_repo_id
            )));
        }
        if self.groups.contains_key(&group.id) {
            return Err(AikidoError::Conflict("issue group"));
        }
        self.group_seq = self.group_seq.max(group.id);
        let arc = Arc::new(group);
        self.groups_by_repo
            .entry(arc.code_repo_id)
            .or_default()
            .insert(arc.id);
        self.groups.insert(arc.id, Arc::clone(&arc));
        Ok(arc)
    }

    pub(crate) fn replace_group(
        &mut self,
        group: IssueGroup,
    ) -> Result<Arc<IssueGroup>, AikidoError> {
        let Some(old) = self.groups.get(&group.id) else {
            return Err(AikidoError::NotFound("issue group"));
        };
        if old.code_repo_id != group.code_repo_id {
            if !self.repos.contains_key(&group.code_repo_id) {
                return Err(AikidoError::Invalid(format!(
                    "code_repo_id {} does not exist",
                    group.code_repo_id
                )));
            }
            if let Some(set) = self.groups_by_repo.get_mut(&old.code_repo_id) {
                set.remove(&group.id);
            }
            self.groups_by_repo
                .entry(group.code_repo_id)
                .or_default()
                .insert(group.id);
        }
        let arc = Arc::new(group);
        self.groups.insert(arc.id, Arc::clone(&arc));
        Ok(arc)
    }

    pub(crate) fn delete_group(&mut self, id: i64) -> Result<(), AikidoError> {
        let Some(group) = self.groups.remove(&id) else {
            return Err(AikidoError::NotFound("issue group"));
        };
        if let Some(set) = self.groups_by_repo.get_mut(&group.code_repo_id) {
            set.remove(&id);
        }
        if let Some(issue_ids) = self.issues_by_group.remove(&id) {
            for issue_id in issue_ids {
                if let Some(issue) = self.issues.remove(&issue_id)
                    && let Some(by_repo) = self.issues_by_repo.get_mut(&issue.code_repo_id)
                {
                    by_repo.remove(&issue_id);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn insert_issue(&mut self, issue: Issue) -> Result<Arc<Issue>, AikidoError> {
        if !self.groups.contains_key(&issue.group_id) {
            return Err(AikidoError::Invalid(format!(
                "group_id {} does not exist",
                issue.group_id
            )));
        }
        if !self.repos.contains_key(&issue.code_repo_id) {
            return Err(AikidoError::Invalid(format!(
                "code_repo_id {} does not exist",
                issue.code_repo_id
            )));
        }
        if self.issues.contains_key(&issue.id) {
            return Err(AikidoError::Conflict("issue"));
        }
        self.issue_seq = self.issue_seq.max(issue.id);
        let arc = Arc::new(issue);
        self.issues_by_group
            .entry(arc.group_id)
            .or_default()
            .insert(arc.id);
        self.issues_by_repo
            .entry(arc.code_repo_id)
            .or_default()
            .insert(arc.id);
        self.issues.insert(arc.id, Arc::clone(&arc));
        Ok(arc)
    }

    pub(crate) fn replace_issue(&mut self, issue: Issue) -> Result<Arc<Issue>, AikidoError> {
        if !self.issues.contains_key(&issue.id) {
            return Err(AikidoError::NotFound("issue"));
        }
        let arc = Arc::new(issue);
        self.issues.insert(arc.id, Arc::clone(&arc));
        Ok(arc)
    }

    pub(crate) fn delete_issue(&mut self, id: i64) -> Result<(), AikidoError> {
        let Some(issue) = self.issues.remove(&id) else {
            return Err(AikidoError::NotFound("issue"));
        };
        if let Some(set) = self.issues_by_group.get_mut(&issue.group_id) {
            set.remove(&id);
        }
        if let Some(set) = self.issues_by_repo.get_mut(&issue.code_repo_id) {
            set.remove(&id);
        }
        Ok(())
    }

    /// Resolves `"owner/name"` or `"owner/name@branch"` against seeded code repos.
    pub(crate) fn resolve_repo_ref(&self, reference: &str) -> Result<i64, AikidoError> {
        let (full, branch) = match reference.split_once('@') {
            Some((f, b)) => (f, Some(b)),
            None => (reference, None),
        };
        let Some((project, name)) = full.split_once('/') else {
            return Err(AikidoError::Invalid(format!(
                "code_repo {reference:?} must be owner/name or owner/name@branch"
            )));
        };
        let matches: Vec<i64> = self
            .repos
            .values()
            .filter(|r| {
                r.project.eq_ignore_ascii_case(project)
                    && r.name.eq_ignore_ascii_case(name)
                    && branch.is_none_or(|b| r.branch == b)
            })
            .map(|r| r.id)
            .collect();
        match matches.as_slice() {
            [id] => Ok(*id),
            [] => Err(AikidoError::Invalid(format!(
                "no aikido code repository matches {reference:?}"
            ))),
            _ => Err(AikidoError::Invalid(format!(
                "code_repo {reference:?} matches multiple branches; specify owner/name@branch"
            ))),
        }
    }

    pub(crate) fn revoke_tokens(&mut self, token: Option<&str>, client_id: Option<&str>) {
        let revoke_one = |t: &mut Arc<IssuedToken>| {
            let mut updated = (**t).clone();
            updated.revoked = true;
            *t = Arc::new(updated);
        };
        if let Some(tok) = token {
            if let Some(slot) = self.tokens.get_mut(tok) {
                revoke_one(slot);
            }
            return;
        }
        for slot in self.tokens.values_mut() {
            if client_id.is_none_or(|cid| slot.client_id == cid) {
                revoke_one(slot);
            }
        }
    }
}

fn next_seq(seq: &mut i64) -> Result<i64, AikidoError> {
    let next = seq
        .checked_add(1)
        .ok_or_else(|| AikidoError::Invalid("ID sequence exhausted".to_owned()))?;
    *seq = next;
    Ok(next)
}
