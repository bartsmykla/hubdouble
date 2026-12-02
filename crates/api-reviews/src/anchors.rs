use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use hubdouble_api_pulls::{BasePush, diff_base};
use hubdouble_git::{FileDiff, FileStatus, Git, ObjectId, RefChange};
use hubdouble_model::{
    ApiError, FieldError, Issue, IssueState, ReviewComment, ReviewThread, Side, SubjectType,
};
use hubdouble_store::{
    Deleted, Entity, Issues, Repos, ReviewComments, ReviewThreads, Rows, Tx, TxMut,
};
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
    Ok(diff(tx, git, issue, head)?.1)
}

fn diff(
    tx: &Tx,
    git: &Git,
    issue: &Issue,
    head: ObjectId,
) -> Result<(ObjectId, Vec<FileDiff>), ApiError> {
    let repo = pull_fields(issue)?.head.repo_id.unwrap_or(issue.repo_id);
    let base = diff_base(git, tx, issue)?;
    let start = git.merge_base(tx, repo, base, head)?.unwrap_or(base);
    Ok((start, git.commit_files(tx, repo, Some(start), head)?))
}

pub(crate) type Starts = Rows<Start>;

#[derive(Clone)]
pub(crate) struct Start {
    thread_id: i64,
    commit: ObjectId,
}

impl Entity for Start {
    fn id(&self) -> i64 {
        self.thread_id
    }
}

/// The head that each outdated thread was on when a push outdated it, keyed by thread ID; the
/// rows of a repository go with it.
pub type OutdatedAt = Rows<Outdated>;

/// One row of [`OutdatedAt`]: `commit` is the head before the push that outdated the thread.
#[derive(Clone)]
pub struct Outdated {
    thread_id: i64,
    pub commit: ObjectId,
}

impl Entity for Outdated {
    fn id(&self) -> i64 {
        self.thread_id
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    let threads: Vec<i64> = tx
        .table::<ReviewThreads>()
        .in_repo(repo.id)
        .map(|t| t.id)
        .collect();
    tx.table_mut::<Starts>().remove_all(threads.iter().copied());
    tx.table_mut::<OutdatedAt>().remove_all(threads);
    Ok(())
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
            hunk: String::new(),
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
        if let Some(position) = placement.position {
            hunk_through(patch, position).clone_into(&mut placement.hunk);
        }
        Ok(placement)
    }
}

fn hunk_through(patch: &str, position: i64) -> &str {
    let (mut header, mut end) = (0, 0);
    for (_, row) in (0..=position).zip(patch.split_inclusive('\n')) {
        if row.starts_with("@@ ") {
            header = end;
        }
        end += row.len();
    }
    let hunk = &patch[header..end];
    hunk.strip_suffix('\n').unwrap_or(hunk)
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
        let mut push = BasePush::of(change);
        for issue in on_base {
            if !open_for_threads(tx, &issue)
                || !tx
                    .table::<ReviewThreads>()
                    .children(issue.id)
                    .any(|thread| follows_head(thread) && thread.subject_type == SubjectType::Line)
            {
                continue;
            }
            let head = pull_fields(&issue)?.head.sha.parse()?;
            if let Some(push) = &mut push
                && push.keeps_merge_base(tx, git, head)?
            {
                continue;
            }
            let threads = followed(tx, &issue);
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

fn open_for_threads(tx: &Tx, issue: &Issue) -> bool {
    issue.state == IssueState::Open
        && tx
            .table::<Repos>()
            .get(issue.repo_id)
            .is_some_and(|r| !r.archived)
}

fn followed(tx: &Tx, issue: &Issue) -> Vec<ReviewThread> {
    if !open_for_threads(tx, issue) {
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
}

fn on_left(thread: &ReviewThread) -> bool {
    thread.diff_side == Side::Left || thread.start_diff_side == Some(Side::Left)
}

pub(crate) fn follow_head(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    thread: &ReviewThread,
    at: ObjectId,
) -> Result<(), ApiError> {
    if !follows_head(thread) {
        return Ok(());
    }
    if on_left(thread) {
        let commit = diff(tx, git, issue, at)?.0;
        tx.table_mut::<Starts>().replace(Start {
            thread_id: thread.id,
            commit,
        })?;
    }
    let head: ObjectId = pull_fields(issue)?.head.sha.parse()?;
    if at == head {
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
    let (start, shown) = diff(tx, git, issue, new)?;
    let changed = Changes::new(if old == new {
        Vec::new()
    } else {
        git.commit_files(tx, issue.repo_id, Some(old), new)?
    });
    let ids: HashSet<i64> = threads.iter().map(|t| t.id).collect();
    let mut comments: HashMap<i64, Vec<Arc<ReviewComment>>> = HashMap::new();
    for comment in tx.table::<ReviewComments>().children(issue.id) {
        if ids.contains(&comment.thread_id) {
            comments
                .entry(comment.thread_id)
                .or_default()
                .push(Arc::clone(comment));
        }
    }
    let mut shown_files: HashMap<&str, Vec<&FileDiff>> = HashMap::new();
    for file in &shown {
        shown_files.entry(&file.path).or_default().push(file);
    }
    let mut shown_lines: HashMap<String, HashMap<(Side, i64), i64>> = HashMap::new();
    let mut base_changes: Vec<(ObjectId, Changes)> = Vec::new();
    let new_sha = new.to_string();
    let rehead = |comments: &[Arc<ReviewComment>]| comments.iter().any(|c| c.commit_id != new_sha);
    for thread in threads {
        let file = changed.touching(&thread.path);
        if thread.subject_type == SubjectType::File {
            let comments = comments.get(&thread.id).map_or(&[][..], Vec::as_slice);
            if old != new && (file.is_some() || rehead(comments)) {
                move_file_thread(tx, thread, file, comments, (old, &new_sha))?;
            }
            continue;
        }
        let from = on_left(thread)
            .then(|| tx.table::<Starts>().get(thread.id).map(|s| s.commit))
            .flatten()
            .filter(|from| *from != start);
        let base_file = match from {
            Some(from) => {
                if !base_changes.iter().any(|(seen, _)| *seen == from) {
                    let files = git.commit_files(tx, issue.repo_id, Some(from), start)?;
                    base_changes.push((from, Changes::new(files)));
                }
                base_changes
                    .iter()
                    .find(|(seen, _)| *seen == from)
                    .and_then(|(_, changes)| changes.touching(&thread.path))
            }
            None => None,
        };
        let mut updated = moved(thread, (file, base_file), forced);
        if !updated.is_outdated {
            if !shown_lines.contains_key(&updated.path) {
                let files = shown_files.get(updated.path.as_str());
                let lines = lines_of(files.map_or(&[][..], Vec::as_slice));
                shown_lines.insert(updated.path.clone(), lines);
            }
            if !shown_lines
                .get(&updated.path)
                .is_some_and(|lines| shows(lines, &updated))
            {
                outdate(&mut updated);
            }
        }
        if updated.is_outdated {
            updated.path.clone_from(&thread.path);
            tx.table_mut::<Starts>().remove(thread.id);
        } else if from.is_some() {
            tx.table_mut::<Starts>().replace(Start {
                thread_id: thread.id,
                commit: start,
            })?;
        }
        let position = diff_position(&shown_lines, &updated);
        let comments = comments.get(&thread.id).map_or(&[][..], Vec::as_slice);
        let repositioned = comments.iter().any(|c| c.position != position);
        let sha = if updated.is_outdated {
            file.map(|_| new_sha.as_str())
        } else {
            (old != new).then_some(new_sha.as_str())
        };
        let moves_commit = sha.is_some() && rehead(comments);
        if file.is_some() || updated != *thread || repositioned || moves_commit {
            save(tx, (thread, &updated), (comments, position), (sha, old))?;
        }
    }
    Ok(())
}

type Touched<'c> = &'c (FileDiff, OnceCell<LineMap>);

struct Changes {
    files: Vec<(FileDiff, OnceCell<LineMap>)>,
    at: HashMap<String, usize>,
}

impl Changes {
    fn new(files: Vec<FileDiff>) -> Changes {
        let mut at = HashMap::new();
        for (i, file) in files.iter().enumerate() {
            for path in std::iter::once(&file.path).chain(&file.previous_path) {
                let slot = at.entry(path.clone()).or_insert(i);
                if files[*slot].status == FileStatus::Removed && file.status != FileStatus::Removed
                {
                    *slot = i;
                }
            }
        }
        let files = files.into_iter().map(|f| (f, OnceCell::new())).collect();
        Changes { files, at }
    }

    fn touching(&self, path: &str) -> Option<Touched<'_>> {
        self.files.get(*self.at.get(path)?)
    }
}

fn lines_of(files: &[&FileDiff]) -> HashMap<(Side, i64), i64> {
    let mut positions = HashMap::new();
    for entry in files
        .iter()
        .filter_map(|file| file.patch.as_deref())
        .flat_map(lines)
    {
        positions
            .entry((entry.side, entry.line))
            .or_insert(entry.position);
    }
    positions
}

fn shows(lines: &HashMap<(Side, i64), i64>, thread: &ReviewThread) -> bool {
    let has = |side: Side, line: i64| lines.contains_key(&(side, line));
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

struct LineMap {
    rows: Vec<(i64, Option<i64>)>,
    hunks: Vec<(i64, i64)>,
    end: Option<i64>,
}

impl LineMap {
    fn new(patch: &str) -> LineMap {
        let mut map = LineMap {
            rows: Vec::new(),
            hunks: Vec::new(),
            end: None,
        };
        let (mut old, mut new) = (1, 1);
        for row in patch.lines() {
            if let Some(header) = row.strip_prefix("@@ ") {
                let mut ranges = header.split_ascii_whitespace();
                let Some(old_start) = ranges.next().and_then(range_start) else {
                    return map;
                };
                map.hunks.push((old_start, new - old));
                let Some(new_start) = ranges.next().and_then(range_start) else {
                    return map;
                };
                (old, new) = (old_start, new_start);
                continue;
            }
            match row.as_bytes().first() {
                Some(b'-') => {
                    map.rows.push((old, None));
                    old += 1;
                }
                Some(b'+') => new += 1,
                Some(b' ') => {
                    map.rows.push((old, Some(new)));
                    old += 1;
                    new += 1;
                }
                _ => {}
            }
        }
        map.end = Some(new - old);
        map
    }

    fn line(&self, line: i64) -> Option<i64> {
        if let Ok(row) = self.rows.binary_search_by_key(&line, |&(old, _)| old) {
            return self.rows[row].1;
        }
        let next = self.hunks.partition_point(|&(start, _)| start <= line);
        match self.hunks.get(next) {
            Some(&(_, shift)) => Some(line + shift),
            None => self.end.map(|shift| line + shift),
        }
    }
}

fn moved(
    thread: &ReviewThread,
    (head_file, base_file): (Option<Touched<'_>>, Option<Touched<'_>>),
    forced: bool,
) -> ReviewThread {
    let map = |side: Side, line: i64| {
        let (file, gone) = match side {
            Side::Right => (head_file, forced),
            Side::Left => (base_file, false),
        };
        match file {
            None => Some(line),
            Some((file, _)) if gone || file.status == FileStatus::Removed => None,
            Some((file, lines)) => lines
                .get_or_init(|| LineMap::new(file.patch.as_deref().unwrap_or_default()))
                .line(line),
        }
    };
    let mut updated = thread.clone();
    let renamed = match thread.diff_side {
        Side::Right => head_file.map(|(file, _)| file),
        Side::Left => base_file
            .map(|(file, _)| file)
            .filter(|f| f.previous_path.as_ref() == Some(&thread.path)),
    };
    if let Some(file) = renamed {
        updated.path.clone_from(&file.path);
    }
    updated.line = thread.line.and_then(|line| map(thread.diff_side, line));
    updated.start_line = thread
        .start_line
        .and_then(|line| map(thread.start_diff_side.unwrap_or(thread.diff_side), line));
    if updated.line.is_none() || (updated.start_line.is_none() && thread.start_line.is_some()) {
        outdate(&mut updated);
    }
    updated
}

fn diff_position(
    shown_lines: &HashMap<String, HashMap<(Side, i64), i64>>,
    thread: &ReviewThread,
) -> Option<i64> {
    let line = thread.line.filter(|_| !thread.is_outdated)?;
    shown_lines
        .get(&thread.path)?
        .get(&(thread.diff_side, line))
        .copied()
}

fn move_file_thread(
    tx: &mut TxMut<'_>,
    thread: &ReviewThread,
    file: Option<Touched<'_>>,
    comments: &[Arc<ReviewComment>],
    (old, new): (ObjectId, &str),
) -> Result<(), ApiError> {
    let mut updated = thread.clone();
    let Some((file, _)) = file else {
        return save(tx, (thread, &updated), (comments, None), (Some(new), old));
    };
    if file.status == FileStatus::Removed {
        updated.is_outdated = true;
        return save(tx, (thread, &updated), (comments, None), (None, old));
    }
    updated.path.clone_from(&file.path);
    save(tx, (thread, &updated), (comments, None), (Some(new), old))
}

fn save(
    tx: &mut TxMut<'_>,
    (thread, updated): (&ReviewThread, &ReviewThread),
    (comments, position): (&[Arc<ReviewComment>], Option<i64>),
    (sha, before): (Option<&str>, ObjectId),
) -> Result<(), ApiError> {
    if updated != thread {
        tx.table_mut::<ReviewThreads>()
            .replace(updated.clone())
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    if !updated.is_outdated {
        tx.table_mut::<OutdatedAt>().remove(thread.id);
    } else if !thread.is_outdated {
        tx.table_mut::<OutdatedAt>().replace(Outdated {
            thread_id: thread.id,
            commit: before,
        })?;
    }
    for comment in comments {
        let mut comment = ReviewComment::clone(comment);
        comment.path.clone_from(&updated.path);
        comment.line = updated.line;
        comment.start_line = updated.start_line;
        comment.position = position;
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
    use super::LineMap;

    #[test]
    fn maps_unchanged_lines_and_removes_changed_lines() {
        let map = LineMap::new("@@ -2,3 +2,4 @@\n before\n-old\n+new\n+added\n after");
        assert_eq!(map.line(1), Some(1));
        assert_eq!(map.line(3), None);
        assert_eq!(map.line(4), Some(5));
        assert_eq!(map.line(20), Some(21));
    }

    #[test]
    fn maps_lines_between_and_after_hunks_by_the_lines_added_before_them() {
        let map = LineMap::new(
            "@@ -2,3 +2,4 @@\n before\n-old\n+new\n+added\n after\n@@ -10,2 +11,1 @@\n-gone\n kept",
        );
        assert_eq!(map.line(7), Some(8));
        assert_eq!(map.line(10), None);
        assert_eq!(map.line(11), Some(11));
        assert_eq!(map.line(20), Some(20));
    }
}
