use std::collections::BTreeMap;

use hubdouble_admin::SeedCtx;
use hubdouble_model::{AccountKind, ApiError, Timestamp};
use hubdouble_store::{Accounts, Tx};
use serde::Deserialize;

use crate::gists::{NewGist, insert, new_files};
use crate::stars;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GistSeed {
    id: Option<String>,
    owner: String,
    #[serde(default)]
    public: bool,
    description: Option<String>,
    files: BTreeMap<String, String>,
    created_at: Option<String>,
    #[serde(default)]
    starred_by: Vec<String>,
}

fn user(tx: &Tx, login: &str) -> Result<i64, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .filter(|a| a.kind != AccountKind::Organization)
        .map(|a| a.id)
        .ok_or_else(|| ApiError::unprocessable("No such user"))
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The `gist` kind: a gist with its first revision at `created_at`, `2026-01-01T00:00:00Z`
/// unless given, so the same seed gives the same IDs and versions on every start.
pub(crate) fn gist(ctx: &mut SeedCtx<'_>, body: serde_json::Value) -> Result<(), ApiError> {
    let seed: GistSeed =
        serde_json::from_value(body).map_err(|e| ApiError::unprocessable(e.to_string()))?;
    if seed.id.as_deref().is_some_and(|id| !valid_id(id)) {
        return Err(ApiError::unprocessable(
            "A gist id is 1 to 64 lowercase hex digits",
        ));
    }
    let at = match seed.created_at.as_deref() {
        Some(text) => Timestamp::parse(text)
            .map_err(|_| ApiError::unprocessable("created_at is not an RFC 3339 time"))?,
        None => Timestamp::SEED,
    };
    let owner_id = user(&ctx.tx, &seed.owner)?;
    let starred_by = seed
        .starred_by
        .iter()
        .map(|login| user(&ctx.tx, login))
        .collect::<Result<Vec<i64>, ApiError>>()?;
    let files = new_files(
        seed.files
            .iter()
            .map(|(name, content)| (name.as_str(), Some(content.as_str()))),
    )?;
    let new = NewGist {
        owner_id,
        public: seed.public,
        description: seed.description,
        files,
        at,
    };
    let gist = insert(&mut ctx.tx, seed.id, new)?;
    for user in starred_by {
        stars::add(&mut ctx.tx, gist.id, user, at)?;
    }
    Ok(())
}
