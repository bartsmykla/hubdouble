use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use imara_diff::{Algorithm, Diff, Hunk, InternedInput};

use crate::contract::{EntryMode, FileDiff, FileStatus, GitError, ObjectId};
use crate::odb::Odb;

const BINARY_PROBE: usize = 8000;
const CONTEXT: u32 = 3;
const FUNC_NAME: usize = 80;

pub(crate) type Leaf = (EntryMode, ObjectId);

pub(crate) struct Change {
    pub path: String,
    pub old: Option<Leaf>,
    pub new: Option<Leaf>,
}

pub(crate) fn tree_changes(
    odb: &Odb,
    a: Option<ObjectId>,
    b: Option<ObjectId>,
) -> Result<Vec<Change>, GitError> {
    let mut out = Vec::new();
    walk(odb, a, b, "", &mut out)?;
    out.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(out)
}

fn walk(
    odb: &Odb,
    a: Option<ObjectId>,
    b: Option<ObjectId>,
    prefix: &str,
    out: &mut Vec<Change>,
) -> Result<(), GitError> {
    if a == b {
        return Ok(());
    }
    let mut joined: BTreeMap<&str, (Option<Leaf>, Option<Leaf>)> = BTreeMap::new();
    let ta = a.map(|id| odb.tree(id)).transpose()?;
    let tb = b.map(|id| odb.tree(id)).transpose()?;
    for e in ta.iter().flat_map(|t| t.iter()) {
        joined.entry(&e.name).or_default().0 = Some((e.mode, e.id));
    }
    for e in tb.iter().flat_map(|t| t.iter()) {
        joined.entry(&e.name).or_default().1 = Some((e.mode, e.id));
    }
    for (name, (ea, eb)) in joined {
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let is_tree = |e: &Leaf| e.0 == EntryMode::Tree;
        let (dir_a, dir_b) = (ea.filter(is_tree), eb.filter(is_tree));
        if dir_a.is_some() || dir_b.is_some() {
            walk(odb, dir_a.map(|e| e.1), dir_b.map(|e| e.1), &path, out)?;
        }
        let (leaf_a, leaf_b) = (ea.filter(|e| !is_tree(e)), eb.filter(|e| !is_tree(e)));
        if leaf_a != leaf_b {
            out.push(Change {
                path,
                old: leaf_a,
                new: leaf_b,
            });
        }
    }
    Ok(())
}

const RENAME_CANDIDATES: usize = 100;

pub(crate) fn renames(changes: &[Change]) -> HashMap<usize, usize> {
    type Unused<'a> = (BTreeSet<usize>, HashMap<&'a str, VecDeque<usize>>);
    let mut removed: HashMap<(EntryMode, ObjectId), Unused<'_>> = HashMap::new();
    for (i, c) in changes.iter().enumerate() {
        if let (Some((mode, id)), None) = (c.old, c.new) {
            let (unused, by_name) = removed.entry((kind(mode), id)).or_default();
            unused.insert(i);
            by_name.entry(basename(&c.path)).or_default().push_back(i);
        }
    }
    let mut renamed_from: HashMap<usize, usize> = HashMap::new();
    for (i, c) in changes.iter().enumerate() {
        if let (None, Some((mode, id))) = (c.old, c.new)
            && let Some((unused, by_name)) = removed.get_mut(&(kind(mode), id))
        {
            let same_name = by_name.get_mut(basename(&c.path)).and_then(|queue| {
                while let Some(&r) = queue.front() {
                    if unused.contains(&r) {
                        return Some(r);
                    }
                    queue.pop_front();
                }
                None
            });
            let checked = |r: &usize| unused.range(..*r).nth(RENAME_CANDIDATES - 1).is_none();
            if let Some(from) = same_name
                .filter(checked)
                .or_else(|| unused.first().copied())
            {
                unused.remove(&from);
                renamed_from.insert(i, from);
            }
        }
    }
    renamed_from
}

fn partners<'c>(changes: &'c [Change], moves: &HashMap<usize, usize>) -> HashMap<&'c str, &'c str> {
    moves
        .iter()
        .flat_map(|(&to, &from)| {
            let (to, from) = (changes[to].path.as_str(), changes[from].path.as_str());
            [(to, from), (from, to)]
        })
        .collect()
}

fn basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

pub(crate) fn file_diffs(odb: &Odb, changes: &[Change]) -> Result<Vec<FileDiff>, GitError> {
    let renamed_from = renames(changes);
    let consumed: std::collections::HashSet<usize> = renamed_from.values().copied().collect();
    let mut out = Vec::with_capacity(changes.len());
    for (i, c) in changes.iter().enumerate() {
        if consumed.contains(&i) {
            continue;
        }
        if let Some(from) = renamed_from.get(&i) {
            let (mode, id) = c.new.unwrap_or((EntryMode::File, ObjectId::NULL));
            out.push(FileDiff {
                path: c.path.clone(),
                previous_path: Some(changes[*from].path.clone()),
                status: FileStatus::Renamed,
                blob: id,
                mode,
                additions: 0,
                deletions: 0,
                patch: None,
            });
            continue;
        }
        for (old, new) in sections(c.old, c.new) {
            let status = match (old, new) {
                (None, _) => FileStatus::Added,
                (_, None) => FileStatus::Removed,
                _ => FileStatus::Modified,
            };
            let (mode, blob) = new.or(old).unwrap_or((EntryMode::File, ObjectId::NULL));
            let (patch, additions, deletions) = patch(odb, old, new)?;
            out.push(FileDiff {
                path: c.path.clone(),
                previous_path: None,
                status,
                blob,
                mode,
                additions,
                deletions,
                patch,
            });
        }
    }
    out.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(out)
}

pub(crate) fn kind(mode: EntryMode) -> EntryMode {
    match mode {
        EntryMode::Executable => EntryMode::File,
        other => other,
    }
}

/// The sides of each section that git's patch output gives the change from `old` to `new` at
/// one path: the change itself, or, when the entry changes type (a regular file, a symlink or
/// a submodule), the removal of the old entry and then the addition of the new one.
pub(crate) fn sections(
    old: Option<Leaf>,
    new: Option<Leaf>,
) -> impl Iterator<Item = (Option<Leaf>, Option<Leaf>)> {
    let split = matches!((old, new), (Some(a), Some(b)) if kind(a.0) != kind(b.0));
    let parts = if split {
        [Some((old, None)), Some((None, new))]
    } else {
        [Some((old, new)), None]
    };
    parts.into_iter().flatten()
}

pub(crate) fn data(odb: &Odb, (mode, id): Leaf) -> Result<Arc<[u8]>, GitError> {
    if mode == EntryMode::Submodule {
        return Ok(Arc::from(format!("Subproject commit {id}\n").into_bytes()));
    }
    odb.blob(id)
}

fn content(odb: &Odb, side: Option<Leaf>) -> Result<Arc<[u8]>, GitError> {
    side.map_or_else(|| Ok(Arc::from([])), |leaf| data(odb, leaf))
}

pub(crate) fn text(bytes: &[u8]) -> Option<&str> {
    if bytes[..bytes.len().min(BINARY_PROBE)].contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

fn patch(
    odb: &Odb,
    old: Option<Leaf>,
    new: Option<Leaf>,
) -> Result<(Option<String>, u64, u64), GitError> {
    let (a, b) = (content(odb, old)?, content(odb, new)?);
    let (Some(a), Some(b)) = (text(&a), text(&b)) else {
        return Ok((None, 0, 0));
    };
    Ok(text_patch(a, b))
}

fn range(start: u32, len: u32) -> String {
    match len {
        0 => format!("{start},0"),
        1 => format!("{}", start + 1),
        _ => format!("{},{len}", start + 1),
    }
}

fn func_name(line: &str) -> Option<&str> {
    let first = line.bytes().next()?;
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'$') {
        return None;
    }
    let mut end = line.len().min(FUNC_NAME);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    Some(line[..end].trim_end_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']))
}

fn line(out: &mut String, sign: char, text: &str) {
    out.push(sign);
    out.push_str(text);
    if !text.ends_with('\n') {
        out.push_str("\n\\ No newline at end of file\n");
    }
}

pub(crate) fn merge_lines(origin: &str, ours: &str, theirs: &str) -> Option<String> {
    let base = InternedInput::new(origin, ours);
    let mut hunks = edits(&base);
    hunks.extend(edits(&InternedInput::new(origin, theirs)));
    hunks.sort_unstable();
    hunks.dedup();
    let line = |i: u32| base.interner[base.before[i as usize]];
    let mut out = String::with_capacity(ours.len().max(theirs.len()));
    let mut pos = 0;
    let mut changed = false;
    for (start, end, lines) in hunks {
        if changed && start <= pos {
            return None;
        }
        out.extend((pos..start).map(line));
        out.push_str(&lines);
        pos = end;
        changed = true;
    }
    let len = u32::try_from(base.before.len()).unwrap_or(u32::MAX);
    out.extend((pos..len).map(line));
    Some(out)
}

fn edits(input: &InternedInput<&str>) -> Vec<(u32, u32, String)> {
    Diff::compute(Algorithm::Histogram, input)
        .hunks()
        .map(|h| {
            let lines = (h.after.start..h.after.end)
                .map(|i| input.interner[input.after[i as usize]])
                .collect();
            (h.before.start, h.before.end, lines)
        })
        .collect()
}

pub(crate) fn within(
    odb: &Odb,
    origin: ObjectId,
    base: ObjectId,
    head: ObjectId,
) -> Result<bool, GitError> {
    let taken = tree_changes(odb, Some(origin), Some(base))?;
    let renamed = renames(&taken);
    let now = tree_changes(odb, Some(base), Some(head))?;
    let taken_at = |path: &str| taken.binary_search_by(|t| t.path.as_str().cmp(path)).ok();
    let at_origin = |c: &Change| taken_at(&c.path).map_or(c.old, |i| taken[i].old);
    let shown = if now
        .iter()
        .any(|c| at_origin(c).is_some() != c.new.is_some())
    {
        tree_changes(odb, Some(origin), Some(head))?
    } else {
        Vec::new()
    };
    let (shown_moves, moves) = (renames(&shown), renames(&now));
    let (was, is) = (partners(&shown, &shown_moves), partners(&now, &moves));
    if now.iter().any(|c| {
        c.old.is_some() != c.new.is_some()
            && taken_at(&c.path).is_none()
            && was.get(c.path.as_str()) != is.get(c.path.as_str())
    }) {
        return Ok(false);
    }
    let approved_from: HashMap<&str, Option<Leaf>> = shown_moves
        .into_iter()
        .map(|(to, from)| (shown[to].path.as_str(), shown[from].old))
        .collect();
    let origin_of = |i: usize| renamed.get(&i).map_or(taken[i].old, |&r| taken[r].old);
    let mode = |side: Option<Leaf>| side.map(|(mode, _)| mode);
    for (&to, &from) in &moves {
        let (to, from) = (&now[to], &now[from]);
        if let Some(i) = taken_at(&from.path)
            && mode(from.old) != mode(to.new)
            && mode(origin_of(i)) != mode(from.old)
        {
            return Ok(false);
        }
    }
    let sources: std::collections::HashSet<usize> = moves.into_values().collect();
    for (k, change) in now.iter().enumerate() {
        let Some(i) = taken_at(&change.path) else {
            continue;
        };
        let path = change.path.as_str();
        if let Some(to) = was.get(path).filter(|_| !approved_from.contains_key(path)) {
            if is.get(path) == Some(to) {
                continue;
            }
            return Ok(false);
        }
        let from = approved_from
            .get(path)
            .copied()
            .unwrap_or_else(|| origin_of(i));
        let deleted = change.new.is_none() && !sources.contains(&k);
        if deleted && mode(from) != mode(change.old) {
            return Ok(false);
        }
        if !leaf_within(odb, from, change.old, change.new)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn leaf_within(
    odb: &Odb,
    origin: Option<Leaf>,
    base: Option<Leaf>,
    head: Option<Leaf>,
) -> Result<bool, GitError> {
    if base.is_some() != head.is_some() && origin.is_some() != base.is_some() {
        return Ok(false);
    }
    let mode = |side: Option<Leaf>| side.map(|(mode, _)| mode);
    if base.is_some() && head.is_some() && mode(base) != mode(head) && mode(origin) != mode(base) {
        return Ok(false);
    }
    let blob = |side: Option<Leaf>| side.map(|(_, id)| id);
    if blob(base) == blob(head) || blob(base) == blob(origin) {
        return Ok(true);
    }
    let regular = |side: Option<Leaf>| {
        side.is_none_or(|(mode, _)| matches!(mode, EntryMode::File | EntryMode::Executable))
    };
    if ![origin, base, head].into_iter().all(regular) {
        return Ok(false);
    }
    let (o, b, h) = (
        content(odb, origin)?,
        content(odb, base)?,
        content(odb, head)?,
    );
    Ok(match (text(&o), text(&b), text(&h)) {
        (Some(o), Some(b), Some(h)) => lines_within(o, b, h),
        _ => false,
    })
}

fn patch_diff(input: &InternedInput<&str>) -> Diff {
    let mut diff = Diff::compute(Algorithm::Histogram, input);
    diff.postprocess_lines(input);
    diff
}

fn lines_within(origin: &str, base: &str, head: &str) -> bool {
    let shown = InternedInput::new(origin, head);
    let shown_diff = patch_diff(&shown);
    let taken = InternedInput::new(origin, base);
    let taken_diff = patch_diff(&taken);
    let count = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
    let mut origin_line = 0;
    let kept: Vec<Option<u32>> = (0..count(taken.after.len()))
        .map(|line| {
            if taken_diff.is_added(line) {
                return None;
            }
            while taken_diff.is_removed(origin_line) {
                origin_line += 1;
            }
            origin_line += 1;
            Some(origin_line - 1)
        })
        .collect();
    let new = InternedInput::new(base, head);
    let new_diff = patch_diff(&new);
    let removed_as_shown = (0..count(new.before.len())).all(|line| {
        !new_diff.is_removed(line) || kept[line as usize].is_some_and(|o| shown_diff.is_removed(o))
    });
    removed_as_shown
        && (0..count(new.after.len()))
            .all(|line| !new_diff.is_added(line) || shown_diff.is_added(line))
}

pub(crate) fn text_patch(a: &str, b: &str) -> (Option<String>, u64, u64) {
    let input = InternedInput::new(a, b);
    let diff = patch_diff(&input);
    let hunks: Vec<Hunk> = diff.hunks().collect();
    if hunks.is_empty() {
        return (None, 0, 0);
    }
    let old = |i: u32| input.interner[input.before[i as usize]];
    let new = |i: u32| input.interner[input.after[i as usize]];
    let old_len = u32::try_from(input.before.len()).unwrap_or(u32::MAX);
    let mut out = String::new();
    let mut func = "";
    let mut searched = 0;
    let mut i = 0;
    while i < hunks.len() {
        let mut j = i;
        while j + 1 < hunks.len() && hunks[j + 1].before.start - hunks[j].before.end <= 2 * CONTEXT
        {
            j += 1;
        }
        let (first, last) = (&hunks[i], &hunks[j]);
        let prev_end = if i == 0 { 0 } else { hunks[i - 1].before.end };
        let next_start = hunks.get(j + 1).map_or(old_len, |h| h.before.start);
        let pre = CONTEXT.min(first.before.start - prev_end);
        let post = CONTEXT.min(next_start - last.before.end);
        let (old_start, old_end) = (first.before.start - pre, last.before.end + post);
        let (new_start, new_end) = (first.after.start - pre, last.after.end + post);
        out.push_str("@@ -");
        out.push_str(&range(old_start, old_end - old_start));
        out.push_str(" +");
        out.push_str(&range(new_start, new_end - new_start));
        out.push_str(" @@");
        if let Some(found) = (searched..old_start).rev().find_map(|k| func_name(old(k))) {
            func = found;
        }
        searched = old_start;
        if !func.is_empty() {
            out.push(' ');
            out.push_str(func);
        }
        out.push('\n');
        let mut pos = old_start;
        for h in &hunks[i..=j] {
            (pos..h.before.start).for_each(|k| line(&mut out, ' ', old(k)));
            h.before.clone().for_each(|k| line(&mut out, '-', old(k)));
            h.after.clone().for_each(|k| line(&mut out, '+', new(k)));
            pos = h.before.end;
        }
        (pos..old_end).for_each(|k| line(&mut out, ' ', old(k)));
        i = j + 1;
    }
    out.pop();
    (
        Some(out),
        u64::from(diff.count_additions()),
        u64::from(diff.count_removals()),
    )
}
