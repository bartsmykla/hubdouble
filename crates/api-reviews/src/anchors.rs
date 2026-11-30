use std::sync::Arc;

use hubdouble_api_pulls::diff_base;
use hubdouble_git::{FileDiff, FileStatus, Git, ObjectId, RefChange};
use hubdouble_model::{ApiError, FieldError, Issue, IssueState, ReviewThread, Side, SubjectType};
use hubdouble_store::{Issues, Repos, ReviewComments, ReviewThreads, Tx, TxMut};
use serde::Deserialize;

use crate::{invalid, view::pull_fields};

#[derive(Default, Deserialize)]
pub struct Anchor {
    pub path: String,
    pub line: Option<i64>,
    pub start_line: Option<i64>,
    pub side: Option<Side>,
    pub start_side: Option<Side>,
    pub position: Option<i64>,
    pub subject_type: Option<SubjectType>,
}

pub struct Placement {
    pub path: String,
    pub line: Option<i64>,
    pub start_line: Option<i64>,
    pub side: Side,
    pub start_side: Option<Side>,
    pub position: Option<i64>,
    pub subject_type: SubjectType,
    pub hunk: String,
}

fn bad(field: &str) -> ApiError {
    invalid(
        "PullRequestReviewComment",
        field,
        "The comment must target the pull request diff",
    )
}

pub fn commit(
    tx: &Tx,
    git: &Git,
    issue: &Issue,
    requested: Option<&str>,
) -> Result<ObjectId, ApiError> {
    let pull = pull_fields(issue)?;
    let sha = requested.unwrap_or(&pull.head.sha);
    let id = sha.parse().map_err(|_| bad("commit_id"))?;
    let head_repo = pull.head.repo_id.unwrap_or(issue.repo_id);
    if git.peel_to_commit(tx, head_repo, id).ok() != Some(id) {
        return Err(bad("commit_id"));
    }
    if !in_pull(tx, git, issue, id)? {
        return Err(outside());
    }
    Ok(id)
}

pub fn thread_commit(
    tx: &Tx,
    git: &Git,
    issue: &Issue,
    pending: Option<&str>,
) -> Result<ObjectId, ApiError> {
    if let Some(id) = pending.and_then(|sha| sha.parse().ok())
        && in_pull(tx, git, issue, id)?
    {
        return Ok(id);
    }
    commit(tx, git, issue, None)
}

fn outside() -> ApiError {
    let field = "pull_request_review_thread.end_commit_oid";
    ApiError::unprocessable("Validation Failed").with_error(FieldError {
        resource: "PullRequestReviewComment".to_owned(),
        field: field.to_owned(),
        code: "custom".to_owned(),
        message: Some(format!("{field} is not part of the pull request")),
        value: None,
    })
}

fn in_pull(tx: &Tx, git: &Git, issue: &Issue, id: ObjectId) -> Result<bool, ApiError> {
    let pull = pull_fields(issue)?;
    let repo = pull.head.repo_id.unwrap_or(issue.repo_id);
    let head: ObjectId = pull.head.sha.parse()?;
    let base = diff_base(git, tx, issue)?;
    Ok(id == head
        || (git.is_ancestor(tx, repo, id, head)? && !git.is_ancestor(tx, repo, id, base)?))
}

pub fn files(tx: &Tx, git: &Git, issue: &Issue, head: ObjectId) -> Result<Vec<FileDiff>, ApiError> {
    let pull = pull_fields(issue)?;
    let base = diff_base(git, tx, issue)?;
    Ok(git
        .compare(tx, pull.head.repo_id.unwrap_or(issue.repo_id), base, head)?
        .files)
}

fn range_start(text: &str) -> Option<i64> {
    text.get(1..)?.split(',').next()?.parse().ok()
}

#[derive(Clone, Copy)]
struct DiffLine {
    side: Side,
    line: i64,
    position: i64,
}

fn lines(patch: &str) -> impl Iterator<Item = DiffLine> {
    let (mut left, mut right, mut position) = (0, 0, -1);
    patch.lines().flat_map(move |text| {
        position += 1;
        if let Some(range) = text.strip_prefix("@@ ") {
            let mut parts = range.split_ascii_whitespace();
            left = parts.next().and_then(range_start).unwrap_or_default();
            right = parts.next().and_then(range_start).unwrap_or_default();
            return [None, None].into_iter().flatten();
        }
        let old = DiffLine {
            side: Side::Left,
            line: left,
            position,
        };
        let new = DiffLine {
            side: Side::Right,
            line: right,
            position,
        };
        let pair = match text.as_bytes().first() {
            Some(b'-') => {
                left += 1;
                [Some(old), None]
            }
            Some(b'+') => {
                right += 1;
                [None, Some(new)]
            }
            Some(b' ') => {
                left += 1;
                right += 1;
                [Some(old), Some(new)]
            }
            _ => [None, None],
        };
        pair.into_iter().flatten()
    })
}

impl Anchor {
    pub fn locate(self, files: &[FileDiff]) -> Result<Placement, ApiError> {
        let mut same_path = files.iter().filter(|file| file.path == self.path);
        let file = match (same_path.next(), same_path.next()) {
            (None, _) => return Err(bad("path")),
            (Some(only), None) => only,
            (Some(first), Some(second)) if self.side.is_none() && self.position.is_some() => {
                let has_position = |file: &&FileDiff| {
                    lines(file.patch.as_deref().unwrap_or_default())
                        .any(|line| Some(line.position) == self.position)
                };
                [first, second]
                    .into_iter()
                    .find(has_position)
                    .unwrap_or(first)
            }
            (Some(first), Some(second)) => {
                let wanted = match self.side.unwrap_or(Side::Right) {
                    Side::Right => FileStatus::Added,
                    Side::Left => FileStatus::Removed,
                };
                if second.status == wanted {
                    second
                } else {
                    first
                }
            }
        };
        let patch = file.patch.as_deref().unwrap_or_default();
        let subject_type = self.subject_type.unwrap_or(SubjectType::Line);
        let mut placement = Placement {
            path: self.path,
            line: self.line,
            start_line: self.start_line,
            side: self.side.unwrap_or(Side::Right),
            start_side: self.start_side,
            position: self.position,
            subject_type,
            hunk: patch.to_owned(),
        };
        if subject_type == SubjectType::File {
            if placement.line.is_some()
                || placement.start_line.is_some()
                || placement.position.is_some()
            {
                return Err(bad("subject_type"));
            }
            return Ok(placement);
        }
        if let Some(position) = self.position {
            let found = lines(patch)
                .filter(|line| line.position == position)
                .last()
                .ok_or_else(|| bad("position"))?;
            placement.line = Some(found.line);
            placement.side = found.side;
        } else {
            let line = self.line.ok_or_else(|| bad("line"))?;
            let found = lines(patch)
                .find(|entry| entry.line == line && entry.side == placement.side)
                .ok_or_else(|| bad("line"))?;
            placement.position = Some(found.position);
        }
        if let Some(start) = self.start_line {
            let side = self.start_side.unwrap_or(placement.side);
            if placement.line.is_some_and(|line| start >= line)
                || !lines(patch).any(|entry| entry.line == start && entry.side == side)
            {
                return Err(bad("start_line"));
            }
            placement.start_side = Some(side);
        }
        Ok(placement)
    }
}

pub(crate) fn pull_head(name: &str) -> Option<i64> {
    name.strip_prefix("refs/pull/")?
        .strip_suffix("/head")?
        .parse()
        .ok()
}

pub fn ref_changed(tx: &mut TxMut<'_>, git: &Git, change: &RefChange) -> Result<(), ApiError> {
    let Some(new) = change.new else {
        return Ok(());
    };
    if let Some(branch) = change.name.strip_prefix("refs/heads/") {
        let on_base: Vec<Arc<Issue>> = tx
            .table::<Issues>()
            .in_repo(change.repo_id)
            .filter(|issue| {
                issue
                    .pull
                    .as_ref()
                    .is_some_and(|p| p.base.ref_name == branch)
            })
            .cloned()
            .collect();
        for issue in on_base {
            let threads = followed(tx, &issue);
            if threads.is_empty() {
                continue;
            }
            let head = pull_fields(&issue)?.head.sha.parse()?;
            move_threads(tx, git, &issue, &threads, (head, head), false)?;
        }
        return Ok(());
    }
    let (Some(old), Some(number)) = (change.old, pull_head(&change.name)) else {
        return Ok(());
    };
    let Some(issue) = tx
        .table::<Issues>()
        .by_number(change.repo_id, number)
        .cloned()
    else {
        return Ok(());
    };
    let threads = followed(tx, &issue);
    move_threads(tx, git, &issue, &threads, (old, new), change.forced)
}

fn followed(tx: &Tx, issue: &Issue) -> Vec<ReviewThread> {
    let open = issue.state == IssueState::Open
        && tx
            .table::<Repos>()
            .get(issue.repo_id)
            .is_some_and(|r| !r.archived);
    if !open {
        return Vec::new();
    }
    tx.table::<ReviewThreads>()
        .children(issue.id)
        .filter(|thread| follows_head(thread))
        .map(|thread| ReviewThread::clone(thread))
        .collect()
}

fn follows_head(thread: &ReviewThread) -> bool {
    !thread.is_outdated
        && thread.subject_type == SubjectType::Line
        && thread.diff_side == Side::Right
}

pub(crate) fn follow_head(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    thread: &ReviewThread,
    at: ObjectId,
) -> Result<(), ApiError> {
    let head: ObjectId = pull_fields(issue)?.head.sha.parse()?;
    if at == head || !follows_head(thread) {
        return Ok(());
    }
    let forced = !git.is_ancestor(tx, issue.repo_id, at, head)?;
    move_threads(
        tx,
        git,
        issue,
        std::slice::from_ref(thread),
        (at, head),
        forced,
    )
}

fn move_threads(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    threads: &[ReviewThread],
    (old, new): (ObjectId, ObjectId),
    forced: bool,
) -> Result<(), ApiError> {
    if threads.is_empty() {
        return Ok(());
    }
    let shown = files(tx, git, issue, new)?;
    let changed = if old == new {
        Vec::new()
    } else {
        git.commit_files(tx, issue.repo_id, Some(old), new)?
    };
    let new_sha = new.to_string();
    for thread in threads {
        let file = changed.iter().find(|file| {
            file.path == thread.path || file.previous_path.as_ref() == Some(&thread.path)
        });
        let mut updated = file.map_or_else(|| thread.clone(), |file| moved(thread, file, forced));
        if !updated.is_outdated && !shows(&shown, &updated) {
            outdate(&mut updated);
        }
        if file.is_some() || updated != *thread {
            save(tx, thread, &updated, file.map(|_| new_sha.as_str()))?;
        }
    }
    Ok(())
}

fn shows(files: &[FileDiff], thread: &ReviewThread) -> bool {
    let has = |side: Side, line: i64| {
        files
            .iter()
            .filter(|file| file.path == thread.path)
            .any(|file| {
                file.patch.as_deref().is_none_or(|patch| {
                    lines(patch).any(|entry| entry.side == side && entry.line == line)
                })
            })
    };
    thread.line.is_some_and(|line| has(thread.diff_side, line))
        && thread
            .start_line
            .is_none_or(|start| has(thread.start_diff_side.unwrap_or(thread.diff_side), start))
}

fn outdate(thread: &mut ReviewThread) {
    thread.is_outdated = true;
    thread.line = None;
    thread.start_line = None;
}

fn mapped_line(patch: &str, line: i64) -> Option<i64> {
    let (mut old, mut new) = (1, 1);
    for row in patch.lines() {
        if let Some(header) = row.strip_prefix("@@ ") {
            let mut ranges = header.split_ascii_whitespace();
            let old_start = ranges.next().and_then(range_start)?;
            if line < old_start {
                return Some(line + new - old);
            }
            old = old_start;
            new = ranges.next().and_then(range_start)?;
            continue;
        }
        match row.as_bytes().first() {
            Some(b'-') if old == line => return None,
            Some(b'-') => old += 1,
            Some(b'+') => new += 1,
            Some(b' ') if old == line => return Some(new),
            Some(b' ') => {
                old += 1;
                new += 1;
            }
            _ => {}
        }
    }
    Some(line + new - old)
}

fn moved(thread: &ReviewThread, file: &FileDiff, forced: bool) -> ReviewThread {
    let patch = file.patch.as_deref();
    let map = |line: i64| patch.map_or(Some(line), |patch| mapped_line(patch, line));
    let mut updated = thread.clone();
    updated.path.clone_from(&file.path);
    if forced || file.status == FileStatus::Removed {
        updated.line = None;
    } else {
        updated.line = thread.line.and_then(map);
        if thread.start_diff_side == Some(Side::Right) {
            updated.start_line = thread.start_line.and_then(map);
        }
    }
    if updated.line.is_none() || (updated.start_line.is_none() && thread.start_line.is_some()) {
        outdate(&mut updated);
    }
    updated
}

fn save(
    tx: &mut TxMut<'_>,
    thread: &ReviewThread,
    updated: &ReviewThread,
    sha: Option<&str>,
) -> Result<(), ApiError> {
    if updated != thread {
        tx.table_mut::<ReviewThreads>()
            .replace(updated.clone())
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    let comments: Vec<_> = tx
        .table::<ReviewComments>()
        .children(thread.issue_id)
        .filter(|c| c.thread_id == thread.id)
        .cloned()
        .collect();
    for comment in comments {
        let mut comment = (*comment).clone();
        comment.path.clone_from(&updated.path);
        comment.line = updated.line;
        comment.start_line = updated.start_line;
        comment.position = None;
        if let Some(sha) = sha {
            sha.clone_into(&mut comment.commit_id);
        }
        tx.table_mut::<ReviewComments>()
            .replace(comment)
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::mapped_line;

    #[test]
    fn maps_unchanged_lines_and_removes_changed_lines() {
        let patch = "@@ -2,3 +2,4 @@\n before\n-old\n+new\n+added\n after";
        assert_eq!(mapped_line(patch, 1), Some(1));
        assert_eq!(mapped_line(patch, 3), None);
        assert_eq!(mapped_line(patch, 4), Some(5));
        assert_eq!(mapped_line(patch, 20), Some(21));
    }
}
