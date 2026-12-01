use std::collections::{BTreeMap, HashMap};

use hubdouble_admin::{Registrar, SeedCtx};
use hubdouble_model::{ApiError, Repo};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, Repos, Table, TxMut};
use serde::ser::SerializeMap as _;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::METADATA;
use crate::admin::{decode, repo_by_full_name};

/// The bytes of code per language that the seed gives a repository, most bytes first, by
/// repository ID. GitHub computes them from the files; hubdouble only stores them.
#[derive(Clone, Default)]
pub(crate) struct RepoLanguages(HashMap<i64, Vec<(String, u64)>>);

impl Table for RepoLanguages {}

impl RepoLanguages {
    pub(crate) fn holds(&self, repo_id: i64) -> bool {
        self.0.contains_key(&repo_id)
    }
}

struct Languages<'a>(&'a [(String, u64)]);

impl Serialize for Languages<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (language, bytes) in self.0 {
            map.serialize_entry(language, bytes)?;
        }
        map.end()
    }
}

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<RepoLanguages>().on_delete(forget);
    r.rest.handle("repos/list-languages", METADATA, list);
    r.admin.kind("repository_languages", languages_kind);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted
        && tx.table::<RepoLanguages>().holds(repo.id)
    {
        tx.table_mut::<RepoLanguages>().get_mut().0.remove(&repo.id);
    }
    Ok(())
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let languages = ctx.tx().table::<RepoLanguages>().0.get(&repo.id);
    Reply::json(&Languages(languages.map_or(&[], Vec::as_slice)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LanguagesSeed {
    repository: String,
    languages: BTreeMap<String, u64>,
}

fn languages_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: LanguagesSeed = decode(v)?;
    let repo = repo_by_full_name(&ctx.tx, &s.repository)?;
    if s.languages.keys().any(String::is_empty) {
        return Err(ApiError::unprocessable("a language name is empty"));
    }
    let mut languages: Vec<(String, u64)> = s.languages.into_iter().collect();
    languages.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top = languages.first().map(|(name, _)| name.clone());
    if top != repo.language {
        let mut changed = Repo::clone(&repo);
        changed.language = top;
        ctx.tx.table_mut::<Repos>().replace(changed)?;
    }
    let mut table = ctx.tx.table_mut::<RepoLanguages>();
    if languages.is_empty() {
        table.get_mut().0.remove(&repo.id);
    } else {
        table.get_mut().0.insert(repo.id, languages);
    }
    Ok(())
}
