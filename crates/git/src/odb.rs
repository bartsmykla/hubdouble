use std::collections::{BTreeSet, HashMap};
use std::ops::RangeInclusive;
use std::sync::Arc;

use foldhash::fast::FixedState;
use hubdouble_store::Table;
use parking_lot::RwLock;

use crate::contract::{Commit, EntryMode, GitError, ObjectData, ObjectId, TreeEntry};
use crate::encode;
use crate::tree::check_tree_depth;

const SHARDS: usize = 16;
const MAX_PEEL: usize = 16;
pub(crate) const MAX_ROOTS: usize = 64;

#[derive(Clone)]
struct StoredObject {
    data: ObjectData,
    tree_depth: usize,
    generation: u64,
    roots: Option<Arc<[ObjectId]>>,
}

type Objects = HashMap<ObjectId, StoredObject, FixedState>;

#[derive(Default)]
pub(crate) struct Networks(pub(crate) Arc<RwLock<HashMap<i64, Arc<Odb>>>>);

impl Networks {
    fn copied(&self) -> HashMap<i64, Arc<Odb>> {
        self.0
            .read()
            .iter()
            .map(|(root, odb)| (*root, Arc::new(odb.copy())))
            .collect()
    }
}

impl Clone for Networks {
    fn clone(&self) -> Networks {
        Networks(Arc::new(RwLock::new(self.copied())))
    }
}

impl Table for Networks {
    fn restore(&mut self, seeded: &Networks) {
        *self.0.write() = seeded.copied();
    }
}

#[derive(Default)]
pub(crate) struct Odb {
    shards: [RwLock<Objects>; SHARDS],
    commits: RwLock<BTreeSet<ObjectId>>,
}

impl Odb {
    fn shard(&self, id: ObjectId) -> &RwLock<Objects> {
        &self.shards[usize::from(id.0[0]) % SHARDS]
    }

    pub(crate) fn get(&self, id: ObjectId) -> Result<ObjectData, GitError> {
        match self.shard(id).read().get(&id) {
            Some(object) => Ok(object.data.clone()),
            None => Err(GitError::NotFound),
        }
    }

    pub(crate) fn copy(&self) -> Odb {
        let commits = self.commits.read();
        Odb {
            shards: std::array::from_fn(|i| RwLock::new(self.shards[i].read().clone())),
            commits: RwLock::new(commits.clone()),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().len()).sum()
    }

    pub(crate) fn contains(&self, id: ObjectId) -> bool {
        self.shard(id).read().contains_key(&id)
    }

    pub(crate) fn unique_commit(&self, prefix: &str) -> Option<ObjectId> {
        let commits = self.commits.read();
        let mut found = commits.range(prefixed(prefix)?);
        let id = *found.next()?;
        found.next().is_none().then_some(id)
    }

    pub(crate) fn has_commit_prefix(&self, prefix: &str) -> bool {
        prefixed(prefix).is_some_and(|ids| self.commits.read().range(ids).next().is_some())
    }

    pub(crate) fn put(&self, data: ObjectData) -> Result<ObjectId, GitError> {
        self.put_new(data).map(|(id, _)| id)
    }

    pub(crate) fn put_new(&self, data: ObjectData) -> Result<(ObjectId, bool), GitError> {
        let mut tree_depth = 0;
        if let ObjectData::Tree(entries) = &data {
            for entry in entries.iter().filter(|entry| entry.mode == EntryMode::Tree) {
                tree_depth = tree_depth.max(self.tree_depth(entry.id)? + 1);
            }
            check_tree_depth(tree_depth)?;
        }
        let generation = match &data {
            ObjectData::Commit(c) => c
                .parents
                .iter()
                .map(|p| self.generation(*p))
                .max()
                .map_or(1, |g| g.saturating_add(1)),
            _ => 0,
        };
        let id = encode::hash(&data)?;
        let roots = match &data {
            ObjectData::Commit(c) => self.commit_roots(id, &c.parents),
            _ => None,
        };
        let mut commits = matches!(data, ObjectData::Commit(_)).then(|| self.commits.write());
        let mut shard = self.shard(id).write();
        let new = !shard.contains_key(&id);
        if new {
            shard.insert(
                id,
                StoredObject {
                    data,
                    tree_depth,
                    generation,
                    roots,
                },
            );
            if let Some(commits) = &mut commits {
                commits.insert(id);
            }
        }
        Ok((id, new))
    }

    pub(crate) fn remove(&self, id: ObjectId) {
        let mut commits = self.commits.write();
        commits.remove(&id);
        self.shard(id).write().remove(&id);
    }

    pub(crate) fn generation(&self, id: ObjectId) -> u64 {
        self.shard(id)
            .read()
            .get(&id)
            .map_or(u64::MAX, |object| object.generation)
    }

    pub(crate) fn roots(&self, id: ObjectId) -> Option<Arc<[ObjectId]>> {
        self.shard(id)
            .read()
            .get(&id)
            .and_then(|object| object.roots.clone())
    }

    fn commit_roots(&self, id: ObjectId, parents: &[ObjectId]) -> Option<Arc<[ObjectId]>> {
        let Some((first, rest)) = parents.split_first() else {
            return Some(Arc::from([id]));
        };
        let first = self.roots(*first)?;
        if rest.is_empty() {
            return Some(first);
        }
        let rest = rest
            .iter()
            .map(|p| self.roots(*p))
            .collect::<Option<Vec<_>>>()?;
        let mut union: BTreeSet<ObjectId> = first.iter().copied().collect();
        let mut added = false;
        for root in rest.iter().flat_map(|roots| roots.iter()) {
            if union.insert(*root) {
                added = true;
                if union.len() > MAX_ROOTS {
                    return None;
                }
            }
        }
        Some(if added {
            union.into_iter().collect()
        } else {
            first
        })
    }

    fn tree_depth(&self, id: ObjectId) -> Result<usize, GitError> {
        let shard = self.shard(id).read();
        let Some(object) = shard.get(&id) else {
            return Err(GitError::NotFound);
        };
        match object.data {
            ObjectData::Tree(_) => Ok(object.tree_depth),
            _ => Err(GitError::WrongKind),
        }
    }

    pub(crate) fn commit(&self, id: ObjectId) -> Result<Arc<Commit>, GitError> {
        match self.get(id)? {
            ObjectData::Commit(c) => Ok(c),
            _ => Err(GitError::WrongKind),
        }
    }

    pub(crate) fn tree(&self, id: ObjectId) -> Result<Arc<[TreeEntry]>, GitError> {
        match self.get(id)? {
            ObjectData::Tree(t) => Ok(t),
            _ => Err(GitError::WrongKind),
        }
    }

    pub(crate) fn blob(&self, id: ObjectId) -> Result<Arc<[u8]>, GitError> {
        match self.get(id)? {
            ObjectData::Blob(b) => Ok(b),
            _ => Err(GitError::WrongKind),
        }
    }

    pub(crate) fn peel_commit(
        &self,
        mut id: ObjectId,
    ) -> Result<(ObjectId, Arc<Commit>), GitError> {
        for _ in 0..MAX_PEEL {
            match self.get(id)? {
                ObjectData::Commit(c) => return Ok((id, c)),
                ObjectData::Tag(t) => id = t.target,
                _ => return Err(GitError::WrongKind),
            }
        }
        Err(GitError::WrongKind)
    }
}

fn prefixed(prefix: &str) -> Option<RangeInclusive<ObjectId>> {
    let (mut low, mut high) = ([0; 20], [0; 20]);
    for at in 0..40 {
        let nibble = match prefix.as_bytes().get(at) {
            Some(c @ b'0'..=b'9') => (c - b'0', c - b'0'),
            Some(c @ b'a'..=b'f') => (c - b'a' + 10, c - b'a' + 10),
            Some(_) => return None,
            None => (0, 0xf),
        };
        let shift = if at % 2 == 0 { 4 } else { 0 };
        low[at / 2] |= nibble.0 << shift;
        high[at / 2] |= nibble.1 << shift;
    }
    Some(ObjectId(low)..=ObjectId(high))
}
