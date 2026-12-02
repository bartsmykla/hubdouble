use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use hubdouble_model::ApiError;
use hubdouble_store::{Deleted, Repos, Table, Tx, TxMut};

use crate::contract::{ObjectId, Ref};
use crate::odb::Networks;

const MAX_NAME_BYTES: usize = 255;

#[derive(Clone, Default)]
pub(crate) struct Refs {
    by_repo: HashMap<i64, Arc<BTreeMap<String, ObjectId>>>,
    inherited_odbs: HashMap<i64, i64>,
}

impl Table for Refs {}

pub(crate) fn odb_key(tx: &Tx, repo: i64) -> i64 {
    let root = tx.table::<Repos>().root(repo);
    let inherited = &tx.table::<Refs>().inherited_odbs;
    if inherited.is_empty() {
        return root;
    }
    inherited.get(&root).copied().unwrap_or(root)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    let Deleted::Repo(repo) = deleted else {
        return Ok(());
    };
    let heir = match repo.fork_of {
        Some(_) => None,
        None => tx.table::<Repos>().heir(repo.id).map(|r| r.id),
    };
    let key = odb_key(tx, repo.id);
    if repo.fork_of.is_none() && heir.is_none() {
        let networks = Arc::clone(&tx.table::<Networks>().0);
        let removed = networks.write().remove(&key);
        if let Some(odb) = removed {
            tx.on_rollback(move || {
                networks.write().insert(key, odb);
            });
        }
    }
    let refs = tx.table::<Refs>();
    if heir.is_none()
        && !refs.by_repo.contains_key(&repo.id)
        && !refs.inherited_odbs.contains_key(&repo.id)
    {
        return Ok(());
    }
    let mut refs = tx.table_mut::<Refs>();
    let refs = refs.get_mut();
    refs.by_repo.remove(&repo.id);
    refs.inherited_odbs.remove(&repo.id);
    if let Some(heir) = heir {
        refs.inherited_odbs.insert(heir, key);
    }
    Ok(())
}

pub(crate) fn get(tx: &Tx, repo: i64, name: &str) -> Option<ObjectId> {
    tx.table::<Refs>()
        .by_repo
        .get(&repo)
        .and_then(|m| m.get(name))
        .copied()
}

pub(crate) fn set(tx: &mut TxMut<'_>, repo: i64, name: &str, target: Option<ObjectId>) {
    let mut table = tx.table_mut::<Refs>();
    let map = Arc::make_mut(table.get_mut().by_repo.entry(repo).or_default());
    match target {
        Some(id) => {
            map.insert(name.to_owned(), id);
        }
        None => {
            map.remove(name);
        }
    }
}

pub(crate) fn branch_ref(branch: &str) -> String {
    if branch.starts_with("refs/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    }
}

pub(crate) fn default_branch(tx: &Tx, repo: i64) -> String {
    let name = tx
        .table::<Repos>()
        .get(repo)
        .map_or("main", |r| r.default_branch.as_str());
    format!("refs/heads/{name}")
}

pub(crate) fn resolve(tx: &Tx, repo: i64, name: &str) -> Option<ObjectId> {
    let map = tx.table::<Refs>().by_repo.get(&repo)?;
    if name == "HEAD" {
        return map.get(&default_branch(tx, repo)).copied();
    }
    if name.starts_with("refs/") {
        return map.get(name).copied();
    }
    ["refs/", "refs/tags/", "refs/heads/"]
        .iter()
        .find_map(|prefix| map.get(&format!("{prefix}{name}")).copied())
}

pub(crate) fn any(tx: &Tx, repo: i64) -> bool {
    tx.table::<Refs>()
        .by_repo
        .get(&repo)
        .is_some_and(|map| !map.is_empty())
}

pub(crate) fn list(tx: &Tx, repo: i64, prefix: &str) -> Vec<Ref> {
    let Some(map) = tx.table::<Refs>().by_repo.get(&repo) else {
        return Vec::new();
    };
    let full = if prefix.is_empty() || prefix.starts_with("refs/") {
        prefix.to_owned()
    } else {
        format!("refs/{prefix}")
    };
    map.range::<str, _>((
        std::ops::Bound::Included(full.as_str()),
        std::ops::Bound::Unbounded,
    ))
    .take_while(|(name, _)| name.starts_with(&full))
    .map(|(name, target)| Ref {
        name: name.clone(),
        target: *target,
    })
    .collect()
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name
            .strip_prefix("refs/")
            .is_some_and(|rest| !rest.is_empty())
        && !name.as_bytes().ends_with(b".lock")
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && name
            .bytes()
            .all(|b| b > 0x20 && b != 0x7f && !b"~^:?*[\\".contains(&b))
        && name
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
}
