use std::collections::BTreeMap;
use std::sync::Arc;

use hubdouble_model::node_id::{self, Part};
use hubdouble_model::{ApiError, Timestamp};
use hubdouble_store::{Deleted, Entity, Rows, TxMut};
use imara_diff::{Algorithm, Diff, InternedInput};
use sha1::{Digest, Sha1};

const GIST: &str = "G";

pub(crate) type Gists = Rows<Gist>;
pub(crate) type Revisions = Rows<Revision>;
pub(crate) type GistStars = Rows<GistStar>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Gist {
    pub(crate) id: i64,
    pub(crate) key: String,
    pub(crate) node_id: String,
    pub(crate) owner_id: i64,
    pub(crate) public: bool,
    pub(crate) description: Option<String>,
    pub(crate) fork_of: Option<i64>,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
}

impl Gist {
    pub(crate) fn new(id: i64, key: String, owner_id: i64, at: Timestamp) -> Gist {
        Gist {
            node_id: node_id::encode(
                GIST,
                &[Part::Int(0), Part::Int(owner_id), Part::Str(key.clone())],
            ),
            id,
            key,
            owner_id,
            public: false,
            description: None,
            fork_of: None,
            created_at: at,
            updated_at: at,
        }
    }
}

impl Entity for Gist {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.owner_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.key.clone()]
    }
    fn references(&self) -> Vec<i64> {
        self.fork_of.into_iter().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct File {
    pub(crate) content: Arc<str>,
    pub(crate) blob: String,
}

impl File {
    pub(crate) fn new(content: &str) -> File {
        let mut hash = Sha1::new();
        hash.update(format!("blob {}\0", content.len()).as_bytes());
        hash.update(content.as_bytes());
        File {
            content: content.into(),
            blob: hex(&hash.finalize()),
        }
    }
}

pub(crate) type Files = BTreeMap<String, Arc<File>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Revision {
    pub(crate) id: i64,
    pub(crate) gist_id: i64,
    pub(crate) version: String,
    pub(crate) user_id: i64,
    pub(crate) committed_at: Timestamp,
    pub(crate) files: Arc<Files>,
    pub(crate) additions: u32,
    pub(crate) deletions: u32,
}

pub(crate) fn revision_key(gist_id: i64, version: &str) -> String {
    format!("{gist_id}:{version}")
}

impl Revision {
    /// The revision of `files` on `parent`. Its `version` hashes only the parent's version, the
    /// user, the time and the files, so the same seed gives the same versions on every start.
    pub(crate) fn new(
        id: i64,
        gist_id: i64,
        parent: Option<&Revision>,
        user_id: i64,
        committed_at: Timestamp,
        files: Files,
    ) -> Revision {
        let mut hash = Sha1::new();
        hash.update(parent.map_or("", |p| p.version.as_str()).as_bytes());
        hash.update(format!("\n{user_id}\n{}\n", committed_at.unix()).as_bytes());
        for (name, file) in &files {
            hash.update(name.as_bytes());
            hash.update(b"\0");
            hash.update(file.blob.as_bytes());
            hash.update(b"\n");
        }
        let empty = Files::new();
        let (additions, deletions) = changes(parent.map_or(&empty, |p| &p.files), &files);
        Revision {
            id,
            gist_id,
            version: hex(&hash.finalize()),
            user_id,
            committed_at,
            files: Arc::new(files),
            additions,
            deletions,
        }
    }
}

impl Entity for Revision {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.gist_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![revision_key(self.gist_id, &self.version)]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GistStar {
    pub(crate) id: i64,
    pub(crate) gist_id: i64,
    pub(crate) user_id: i64,
    pub(crate) starred_at: Timestamp,
}

pub(crate) fn star_key(gist_id: i64, user_id: i64) -> String {
    format!("{gist_id}:{user_id}")
}

impl Entity for GistStar {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.user_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![star_key(self.gist_id, self.user_id)]
    }
    fn references(&self) -> Vec<i64> {
        vec![self.gist_id]
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
    s
}

/// The 32 hex digits of a new gist's ID, from its row ID, so a seed gives the same IDs on
/// every start.
pub(crate) fn gist_key(id: i64) -> String {
    let mut hash = Sha1::new();
    hash.update(format!("gist {id}").as_bytes());
    let mut key = hex(&hash.finalize());
    key.truncate(32);
    key
}

fn lines(before: &str, after: &str) -> (u32, u32) {
    let input = InternedInput::new(before, after);
    let diff = Diff::compute(Algorithm::Histogram, &input);
    (diff.count_additions(), diff.count_removals())
}

/// The lines added and removed from `before` to `after`; a file renamed with its content kept
/// changes no line, as git's rename detection shows it.
pub(crate) fn changes(before: &Files, after: &Files) -> (u32, u32) {
    let mut added: Vec<&File> = Vec::new();
    let mut removed: Vec<&File> = Vec::new();
    let (mut additions, mut deletions) = (0, 0);
    for (name, file) in after {
        match before.get(name) {
            Some(old) if old.blob == file.blob => {}
            Some(old) => {
                let (a, d) = lines(&old.content, &file.content);
                additions += a;
                deletions += d;
            }
            None => added.push(file),
        }
    }
    for (name, file) in before {
        if !after.contains_key(name) {
            removed.push(file);
        }
    }
    for file in removed {
        if let Some(at) = added.iter().position(|a| a.blob == file.blob) {
            added.swap_remove(at);
        } else {
            deletions += lines(&file.content, "").1;
        }
    }
    for file in added {
        additions += lines("", &file.content).0;
    }
    (additions, deletions)
}

pub(crate) fn remove_gist(tx: &mut TxMut<'_>, gist_id: i64) {
    tx.table_mut::<Revisions>().remove_children(gist_id);
    let stars: Vec<i64> = tx
        .table::<GistStars>()
        .referring(gist_id)
        .map(|s| s.id)
        .collect();
    tx.table_mut::<GistStars>().remove_all(stars);
    tx.table_mut::<Gists>().remove(gist_id);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
pub(crate) fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Account(account) = deleted {
        tx.table_mut::<GistStars>().remove_children(account.id);
        let owned: Vec<i64> = tx
            .table::<Gists>()
            .children(account.id)
            .map(|g| g.id)
            .collect();
        for gist in owned {
            remove_gist(tx, gist);
        }
    }
    Ok(())
}
