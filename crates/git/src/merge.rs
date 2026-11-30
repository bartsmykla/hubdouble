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
    let [origin, ours, theirs] = follow_renames(odb, [origin, ours, theirs], &mut conflicts)?;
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
    let mut edits: [Vec<(&str, Option<Entry>)>; 3] = Default::default();
    for (side, other) in [(0, 1), (1, 0)] {
        for (&from, &(to, was)) in &moved[side] {
            if let Some(&(also, _)) = moved[other].get(from) {
                if also != to {
                    conflicts.push(from.to_owned());
                } else if side == 0 {
                    edits[0].extend([(from, None), (to, was)]);
                }
                continue;
            }
            let Ok(i) = changes[other].binary_search_by(|c| c.path.as_str().cmp(from)) else {
                continue;
            };
            let kind = |entry: Option<Entry>| entry.map(|(mode, _)| diff::kind(mode));
            let Some(kept) = changes[other][i]
                .new
                .filter(|&e| kind(Some(e)) == kind(was))
            else {
                conflicts.push(to.to_owned());
                continue;
            };
            if occupied(odb, origin, to, from)? || occupied(odb, trees[other + 1], to, from)? {
                continue;
            }
            edits[0].extend([(from, None), (to, was)]);
            edits[other + 1].extend([(from, None), (to, Some(kept))]);
        }
    }
    for (side, other) in [(0, 1), (1, 0)] {
        let dirs = renamed_dirs(&moved[side]);
        for added in changes[other].iter().filter(|c| c.old.is_none()) {
            let dir = parent(&added.path);
            if dirs.contains(dir) && !occupied(odb, trees[side + 1], dir, "")? {
                conflicts.push(added.path.clone());
            }
        }
    }
    let mut out = trees;
    for (tree, edits) in out.iter_mut().zip(&edits) {
        if !edits.is_empty() {
            *tree = Some(tree::edit(odb, *tree, edits)?);
        }
    }
    Ok(out)
}

fn renamed_dirs<'a>(moved: &BTreeMap<&'a str, (&'a str, Option<Entry>)>) -> BTreeSet<&'a str> {
    let mut dirs = BTreeSet::new();
    for (&from, &(to, _)) in moved {
        let (mut old, mut new) = (parent(from), parent(to));
        while old != new && !old.is_empty() {
            dirs.insert(old);
            if new.is_empty() || name(old) != name(new) {
                break;
            }
            (old, new) = (parent(old), parent(new));
        }
    }
    dirs
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn occupied(odb: &Odb, root: Option<ObjectId>, path: &str, except: &str) -> Result<bool, GitError> {
    let mut dir = root;
    let mut walked = 0;
    for part in path.split('/') {
        let Some(id) = dir else {
            return Ok(false);
        };
        walked += part.len();
        match odb.tree(id)?.iter().find(|e| e.name == part) {
            None => return Ok(false),
            Some(e) if e.mode == EntryMode::Tree => dir = Some(e.id),
            Some(_) => return Ok(path[..walked] != *except),
        }
        walked += 1;
    }
    match except
        .strip_prefix(path)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        Some(rest) => Ok(!holds_only(odb, dir, rest)?),
        None => Ok(true),
    }
}

fn holds_only(odb: &Odb, dir: Option<ObjectId>, path: &str) -> Result<bool, GitError> {
    let Some(id) = dir else {
        return Ok(false);
    };
    let tree = odb.tree(id)?;
    let [entry] = &*tree else {
        return Ok(false);
    };
    Ok(match path.split_once('/') {
        None => entry.name == path && entry.mode != EntryMode::Tree,
        Some((first, rest)) => {
            entry.name == first
                && entry.mode == EntryMode::Tree
                && holds_only(odb, Some(entry.id), rest)?
        }
    })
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
            let is_dir = |e: Option<Entry>| e.is_none_or(|(m, _)| m == EntryMode::Tree);
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            if is_dir(a) && is_dir(b) {
                let dir =
                    |e: Option<Entry>| e.filter(|(m, _)| *m == EntryMode::Tree).map(|(_, id)| id);
                merge(odb, dir(o), dir(a), dir(b), &path, how, conflicts)?
                    .map(|id| (EntryMode::Tree, id))
            } else if how == How::WriteLines
                && let Some(file) = lines(odb, o, a, b)?
            {
                Some(file)
            } else {
                conflicts.push(path);
                None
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
