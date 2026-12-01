use std::collections::{BTreeMap, BTreeSet};

use crate::contract::{EntryMode, GitError, ObjectData, ObjectId, TreeEntry};
use crate::diff;
use crate::odb::Odb;
use crate::tree;

type Entry = (EntryMode, ObjectId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    Check,
    Write,
    WriteLines,
}

pub(crate) fn trees(
    odb: &Odb,
    origin: Option<ObjectId>,
    ours: Option<ObjectId>,
    theirs: Option<ObjectId>,
    how: How,
) -> Result<Option<ObjectId>, GitError> {
    let mut conflicts = Vec::new();
    let [origin, ours, theirs] = follow_renames(odb, [origin, ours, theirs], how, &mut conflicts)?;
    let tree = merge(odb, origin, ours, theirs, "", how, &mut conflicts)?;
    if conflicts.is_empty() {
        Ok(tree)
    } else {
        conflicts.sort();
        conflicts.dedup();
        Err(GitError::Conflict { paths: conflicts })
    }
}

fn follow_renames(
    odb: &Odb,
    trees: [Option<ObjectId>; 3],
    how: How,
    conflicts: &mut Vec<String>,
) -> Result<[Option<ObjectId>; 3], GitError> {
    let [origin, ours, theirs] = trees;
    if ours == theirs || ours == origin || theirs == origin {
        return Ok(trees);
    }
    let changes = [
        diff::tree_changes(odb, origin, ours)?,
        diff::tree_changes(odb, origin, theirs)?,
    ];
    let moved = changes.each_ref().map(|c| {
        diff::renames(c)
            .into_iter()
            .map(|(to, from)| (c[from].path.as_str(), (c[to].path.as_str(), c[from].old)))
            .collect::<BTreeMap<_, _>>()
    });
    let mut edits: [BTreeMap<String, Option<Entry>>; 3] = Default::default();
    let mut carried = Vec::new();
    let kind = |entry: Option<Entry>| entry.map(|(mode, _)| diff::kind(mode));
    for (side, other) in [(0, 1), (1, 0)] {
        let moves_away = |change: &diff::Change| {
            moved[side]
                .get(change.path.as_str())
                .is_some_and(|&(_, was)| kind(change.new) == kind(was))
        };
        for (&from, &(to, was)) in &moved[side] {
            if let Some(&(also, _)) = moved[other].get(from) {
                if also != to {
                    conflicts.push(from.to_owned());
                } else if side == 0 {
                    clear(odb, origin, to, from, &mut edits[0])?;
                    edits[0].extend([(from.to_owned(), None), (to.to_owned(), was)]);
                }
                continue;
            }
            let Some(change) = find(&changes[other], from) else {
                continue;
            };
            match change.new {
                Some(kept) if kind(Some(kept)) == kind(was) => {
                    if !in_the_way(&changes[other], to, moves_away) {
                        carried.push((side, from, to, was, kept));
                    }
                }
                Some(_) if find(&changes[other], to).is_some_and(|c| c.new.is_some()) => {
                    clear(odb, origin, to, from, &mut edits[0])?;
                    edits[0].extend([(from.to_owned(), None), (to.to_owned(), was)]);
                }
                _ => conflicts.push(to.to_owned()),
            }
        }
    }
    let onto: BTreeMap<(usize, &str), (Option<Entry>, Entry)> = carried
        .iter()
        .map(|&(side, _, to, was, kept)| ((side, to), (was, kept)))
        .collect();
    for &(side, from, to, was, kept) in &carried {
        let other = 1 - side;
        let at = |which: usize| find(&changes[which], to).and_then(|c| c.new);
        let merged = file(odb, how, was, at(side), Some(kept))?;
        let settled = if let Some(&(was, kept)) = onto.get(&(other, to)) {
            let also = file(odb, how, was, at(other), Some(kept))?;
            match (at(side) == at(other), side) {
                (true, 0) => merged.filter(|_| also.is_some()),
                (true, _) => also.filter(|_| merged.is_some()),
                (false, _) => merged.filter(|_| merged == also),
            }
        } else {
            match at(other) {
                Some(added) if at(side) == Some(added) && side == 1 => Some(added),
                Some(added) if at(side) != Some(added) => merged.filter(|&m| m == added),
                _ => merged,
            }
        };
        let Some(entry) = settled else {
            conflicts.push(to.to_owned());
            continue;
        };
        for tree in [0, other + 1] {
            clear(odb, trees[tree], to, from, &mut edits[tree])?;
            edits[tree].insert(from.to_owned(), None);
        }
        for edits in &mut edits {
            edits.insert(to.to_owned(), Some(entry));
        }
    }
    adds_in_renamed_dirs(odb, trees, &changes, &moved, conflicts)?;
    let mut out = trees;
    for (tree, edits) in out.iter_mut().zip(&edits) {
        if !edits.is_empty() {
            let (removed, written): (Vec<_>, Vec<_>) = edits
                .iter()
                .map(|(path, entry)| (path.as_str(), *entry))
                .partition(|(_, entry)| entry.is_none());
            *tree = Some(tree::edit(odb, *tree, &[removed, written].concat())?);
        }
    }
    Ok(out)
}

fn adds_in_renamed_dirs(
    odb: &Odb,
    trees: [Option<ObjectId>; 3],
    changes: &[Vec<diff::Change>; 2],
    moved: &[BTreeMap<&str, (&str, Option<Entry>)>; 2],
    conflicts: &mut Vec<String>,
) -> Result<(), GitError> {
    let renamed = [
        dir_renames(odb, trees, changes, &moved[0], 0, conflicts)?,
        dir_renames(odb, trees, changes, &moved[1], 1, conflicts)?,
    ];
    for (side, other) in [(0, 1), (1, 0)] {
        for added in changes[other].iter().filter(|c| c.old.is_none()) {
            let mut dir = parent(&added.path);
            while !dir.is_empty() && !renamed[side].contains_key(dir) {
                dir = parent(dir);
            }
            if let Some(&new) = renamed[side].get(dir)
                && !renamed[other].contains_key(new)
            {
                conflicts.push(added.path.clone());
            }
        }
    }
    Ok(())
}

fn dir_renames<'a>(
    odb: &Odb,
    trees: [Option<ObjectId>; 3],
    changes: &[Vec<diff::Change>; 2],
    moved: &BTreeMap<&'a str, (&'a str, Option<Entry>)>,
    side: usize,
    conflicts: &mut Vec<String>,
) -> Result<BTreeMap<&'a str, &'a str>, GitError> {
    let mut counts: BTreeMap<&str, BTreeMap<&str, (usize, usize)>> = BTreeMap::new();
    for (&from, &(to, _)) in moved {
        let (mut old, mut new) = (parent(from), parent(to));
        let mut first = 1;
        while old != new && !old.is_empty() {
            let count = counts.entry(old).or_default().entry(new).or_default();
            *count = (count.0 + first, count.1 + 1);
            if new.is_empty() || name(old) != name(new) {
                break;
            }
            (old, new, first) = (parent(old), parent(new), 0);
        }
    }
    let added_in: BTreeSet<&str> = changes[1 - side]
        .iter()
        .filter(|c| c.old.is_none())
        .map(|c| parent(&c.path))
        .collect();
    let adds_in = |dir: &str| added_in.contains(dir);
    let mut renamed = BTreeMap::new();
    for (dir, dests) in counts {
        if is_dir(odb, trees[side + 1], dir)? {
            continue;
        }
        let deep = adds_in(dir);
        let (mut relevant, mut above) = (deep, parent(dir));
        while !relevant && !above.is_empty() {
            relevant = adds_in(above)
                && is_dir(odb, trees[0], above)?
                && !is_dir(odb, trees[side + 1], above)?;
            above = parent(above);
        }
        if !relevant {
            continue;
        }
        let (mut best, mut max, mut tied) = ("", 0, 0);
        for (new, (first, all)) in dests {
            let count = if deep { all } else { first };
            if count == max {
                tied = max;
            } else if count > max {
                (best, max) = (new, count);
            }
        }
        if max == 0 {
            continue;
        }
        if tied == max {
            conflicts.push(dir.to_owned());
        } else {
            renamed.insert(dir, best);
        }
    }
    Ok(renamed)
}

fn clear(
    odb: &Odb,
    root: Option<ObjectId>,
    to: &str,
    from: &str,
    edits: &mut BTreeMap<String, Option<Entry>>,
) -> Result<(), GitError> {
    let mut dir = root;
    let mut end = 0;
    for part in to.split('/') {
        let Some(id) = dir else {
            return Ok(());
        };
        end += part.len();
        let tree = odb.tree(id)?;
        let Some((mode, id)) = child(&tree, part, true)
            .or_else(|| child(&tree, part, false))
            .map(|e| (e.mode, e.id))
        else {
            return Ok(());
        };
        if mode != EntryMode::Tree {
            if to[..end] != *from {
                edits.insert(to[..end].to_owned(), None);
            }
            return Ok(());
        }
        dir = Some(id);
        end += 1;
    }
    for change in diff::tree_changes(odb, dir, None)? {
        let path = format!("{to}/{}", change.path);
        if path != from {
            edits.insert(path, None);
        }
    }
    Ok(())
}

fn find<'c>(changes: &'c [diff::Change], path: &str) -> Option<&'c diff::Change> {
    changes
        .binary_search_by(|c| c.path.as_str().cmp(path))
        .ok()
        .map(|i| &changes[i])
}

fn in_the_way(
    changes: &[diff::Change],
    to: &str,
    moves_away: impl Fn(&diff::Change) -> bool,
) -> bool {
    let written = |c: &diff::Change| c.new.is_some() && !moves_away(c);
    let inside = || to.bytes().chain(*b"/");
    let start = changes.partition_point(|c| c.path.bytes().lt(inside()));
    changes[start..]
        .iter()
        .take_while(|c| c.path.bytes().take(to.len() + 1).eq(inside()))
        .any(written)
        || std::iter::successors(Some(parent(to)), |dir| Some(parent(dir)))
            .take_while(|dir| !dir.is_empty())
            .any(|dir| find(changes, dir).is_some_and(written))
}

fn file(
    odb: &Odb,
    how: How,
    o: Option<Entry>,
    a: Option<Entry>,
    b: Option<Entry>,
) -> Result<Option<Entry>, GitError> {
    Ok(if a == b || b == o {
        a
    } else if a == o {
        b
    } else {
        lines(odb, how, o, a, b)?
    })
}

fn is_dir(odb: &Odb, root: Option<ObjectId>, path: &str) -> Result<bool, GitError> {
    let mut dir = root;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        let Some(id) = dir else {
            return Ok(false);
        };
        dir = child(&odb.tree(id)?, part, true).map(|e| e.id);
    }
    Ok(dir.is_some())
}

fn child<'t>(entries: &'t [TreeEntry], name: &str, dir: bool) -> Option<&'t TreeEntry> {
    let key = |e: &'t TreeEntry| {
        e.name
            .bytes()
            .chain((e.mode == EntryMode::Tree).then_some(b'/'))
    };
    entries
        .binary_search_by(|e| key(e).cmp(name.bytes().chain(dir.then_some(b'/'))))
        .ok()
        .map(|i| &entries[i])
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn entries(odb: &Odb, id: Option<ObjectId>) -> Result<Vec<TreeEntry>, GitError> {
    Ok(match id {
        Some(id) => odb.tree(id)?.to_vec(),
        None => Vec::new(),
    })
}

fn merge(
    odb: &Odb,
    origin: Option<ObjectId>,
    ours: Option<ObjectId>,
    theirs: Option<ObjectId>,
    prefix: &str,
    how: How,
    conflicts: &mut Vec<String>,
) -> Result<Option<ObjectId>, GitError> {
    if ours == theirs || theirs == origin {
        return Ok(ours);
    }
    if ours == origin {
        return Ok(theirs);
    }
    let mut joined: BTreeMap<String, [Option<Entry>; 3]> = BTreeMap::new();
    for (side, id) in [origin, ours, theirs].into_iter().enumerate() {
        for e in entries(odb, id)? {
            joined.entry(e.name).or_default()[side] = Some((e.mode, e.id));
        }
    }
    let mut out = Vec::with_capacity(joined.len());
    for (name, [o, a, b]) in joined {
        let picked = if a == b || b == o {
            a
        } else if a == o {
            b
        } else {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let subtree =
                |e: Option<Entry>| e.filter(|(m, _)| *m == EntryMode::Tree).map(|(_, id)| id);
            let dir = merge(
                odb,
                subtree(o),
                subtree(a),
                subtree(b),
                &path,
                how,
                conflicts,
            )?;
            let blob = |e: Option<Entry>| e.filter(|(m, _)| *m != EntryMode::Tree);
            let (o, a, b) = (blob(o), blob(a), blob(b));
            let file = if a == b || b == o {
                Some(a)
            } else if a == o {
                Some(b)
            } else {
                lines(odb, how, o, a, b)?.map(Some)
            };
            match (dir, file) {
                (None, Some(file)) => file,
                (Some(id), Some(None)) => Some((EntryMode::Tree, id)),
                _ => {
                    conflicts.push(path);
                    None
                }
            }
        };
        if let Some((mode, id)) = picked {
            out.push(TreeEntry { name, mode, id });
        }
    }
    if out.is_empty() {
        return Ok(None);
    }
    if how == How::Check || !conflicts.is_empty() {
        return Ok(Some(ObjectId::NULL));
    }
    tree::put_sorted(odb, out).map(Some)
}

fn lines(
    odb: &Odb,
    how: How,
    o: Option<Entry>,
    a: Option<Entry>,
    b: Option<Entry>,
) -> Result<Option<Entry>, GitError> {
    let (Some(o), Some(a), Some(b)) = (o, a, b) else {
        return Ok(None);
    };
    let regular = |(mode, _): Entry| matches!(mode, EntryMode::File | EntryMode::Executable);
    if ![o, a, b].into_iter().all(regular) {
        return Ok(None);
    }
    let mode = if a.0 == o.0 { b.0 } else { a.0 };
    let id = if a.1 == o.1 || a.1 == b.1 {
        b.1
    } else if b.1 == o.1 {
        a.1
    } else if how != How::WriteLines {
        return Ok(None);
    } else {
        let (origin, ours, theirs) = (odb.blob(o.1)?, odb.blob(a.1)?, odb.blob(b.1)?);
        let (Some(origin), Some(ours), Some(theirs)) =
            (diff::text(&origin), diff::text(&ours), diff::text(&theirs))
        else {
            return Ok(None);
        };
        let Some(merged) = diff::merge_lines(origin, ours, theirs) else {
            return Ok(None);
        };
        odb.put(ObjectData::Blob(merged.into_bytes().into()))?
    };
    Ok(Some((mode, id)))
}
