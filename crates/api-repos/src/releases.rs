use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use bytes::Bytes;
use http::header::LINK;
use hubdouble_admin::{Registrar, SeedCtx};
use hubdouble_auth::{Actor, Target};
use hubdouble_git::{Git, GitError, ObjectId};
use hubdouble_model::{
    AccountKind, ApiError, AssetState, FieldError, Grant, Release, ReleaseAsset, Repo, Requirement,
    Scope, Timestamp, node_id,
};
use hubdouble_render::{self as render, SimpleUser, Urls};
use hubdouble_rest::{Ctx, Page, PageLimit, Reply, accept_header, media_ranges};
use hubdouble_store::{
    Accounts, Blob, Blobs, Deleted, Issues, ReleaseAssets, Releases, RepoRedirects, Repos, Table,
    Tx, TxMut,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::CONTENTS;
use crate::markdown::{self, Lookup, Mentioned, Place, Referenced};

pub(crate) const CONTENTS_WRITE: Requirement = Requirement {
    any_of: &[Grant::write("contents")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &[],
};

pub(crate) const OCTET_STREAM: &str = "application/octet-stream";
const ASSET_LINK_SECONDS: i64 = 300;

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store
        .register_table::<AssetRemovals>()
        .on_delete(forget_repo);
    r.rest.handle("repos/list-releases", CONTENTS, list);
    r.rest.handle("repos/get-release-by-tag", CONTENTS, by_tag);
    r.rest.handle("repos/get-release-asset", CONTENTS, asset);
    r.admin.kind("release", release_kind);
}

/// The last change of the release or of one of its assets, which a release read sends as
/// `Last-Modified`, so an asset upload, edit or delete never answers a stale `304`.
pub(crate) fn modified_at(tx: &Tx, r: &Release) -> Timestamp {
    tx.table::<ReleaseAssets>()
        .children(r.id)
        .map(|a| a.updated_at)
        .chain(tx.table::<AssetRemovals>().of(r.id))
        .fold(r.updated_at, Timestamp::max)
}

/// The assets of the release in GitHub's order, by name without case.
pub(crate) fn assets_of(tx: &Tx, release_id: i64) -> Vec<&Arc<ReleaseAsset>> {
    let mut assets: Vec<_> = tx.table::<ReleaseAssets>().children(release_id).collect();
    assets.sort_by(|a, b| {
        a.name
            .bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.name.bytes().map(|c| c.to_ascii_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });
    assets
}

pub(crate) fn render(tx: &Tx, urls: &Urls, r: &Release) -> Result<render::Release, ApiError> {
    let repo = tx
        .table::<hubdouble_store::Repos>()
        .get(r.repo_id)
        .ok_or_else(ApiError::not_found)?;
    let full_name = crate::full_name(tx, repo)?;
    let accounts = tx.table::<Accounts>();
    let author = accounts.author(r.author_id);
    let segment = url_tag(r);
    let assets = assets_of(tx, r.id)
        .into_iter()
        .map(|a| {
            let uploader = Some(SimpleUser::new(urls, accounts.author(a.uploader_id)));
            render::ReleaseAsset::new(urls, a, &full_name, &segment, uploader)
        })
        .collect();
    let mut rendered =
        render::Release::new(urls, r, &full_name, SimpleUser::new(urls, author), assets);
    if r.draft {
        rendered.html_url = format!("{}/{full_name}/releases/tag/{segment}", urls.web);
        rendered.tarball_url = None;
        rendered.zipball_url = None;
    }
    Ok(rendered)
}

/// The tag segment of a release's web links: the tag name, or for a draft `untagged-` and 20
/// hex digits that stay the same for the release, as GitHub writes a draft's `html_url` and
/// its assets' `browser_download_url`.
pub(crate) fn url_tag(r: &Release) -> String {
    if !r.draft {
        return r.tag_name.clone();
    }
    let mut out = String::with_capacity(29);
    out.push_str("untagged-");
    for b in Sha256::digest(r.node_id.as_bytes()).iter().take(10) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

struct References<'a> {
    tx: &'a Tx,
    git: &'a Git,
    repo: &'a Repo,
}

impl References<'_> {
    fn repo(&self, owner: &str, name: &str) -> Option<&Arc<Repo>> {
        let owner = self.tx.table::<Accounts>().by_login(owner)?;
        let repo = self.tx.table::<Repos>().by_name(owner.id, name)?;
        (!repo.is_private() || repo.id == self.repo.id).then_some(repo)
    }
}

impl Lookup for References<'_> {
    fn account(&self, login: &str) -> Option<Mentioned> {
        let account = self.tx.table::<Accounts>().by_login(login)?;
        Some(Mentioned {
            organization: account.kind == AccountKind::Organization,
        })
    }

    fn issue(&self, owner: &str, repo: &str, number: i64) -> Option<Referenced> {
        let repo = self.repo(owner, repo)?;
        let issue = self.tx.table::<Issues>().by_number(repo.id, number)?;
        Some(Referenced {
            id: issue.id,
            pull: issue.pull.is_some(),
        })
    }

    fn commit(&self, owner: &str, repo: &str, prefix: &str) -> Option<String> {
        let repo = self.repo(owner, repo)?;
        self.git
            .abbreviated_commit(self.tx, repo.id, prefix)
            .map(|id| id.to_string())
    }

    fn repository(&self, owner: &str, repo: &str) -> bool {
        self.repo(owner, repo).is_some()
    }

    fn same_network(&self, owner: &str, repo: &str) -> bool {
        let repos = self.tx.table::<Repos>();
        self.repo(owner, repo)
            .is_some_and(|r| repos.root(r.id) == repos.root(self.repo.id))
    }

    fn renamed(&self, owner: &str, repo: &str) -> Option<(String, String)> {
        let id = self.tx.table::<RepoRedirects>().get(owner, repo)?;
        let repo = self.tx.table::<Repos>().get(id)?;
        let owner = self.tx.table::<Accounts>().get(repo.owner_id)?;
        let repo = self.repo(&owner.login, &repo.name)?;
        Some((owner.login.clone(), repo.name.clone()))
    }

    fn issue_home(&self, owner: &str, repo: &str) -> Option<(String, String)> {
        let repo = self.repo(owner, repo)?;
        let parent = repo.fork_of.filter(|_| !repo.has_issues)?;
        let parent = self.tx.table::<Repos>().get(parent)?;
        let owner = self.tx.table::<Accounts>().get(parent.owner_id)?;
        Some((owner.login.clone(), parent.name.clone()))
    }
}

/// The `release` payload of release events: the release as the REST API renders it, with the
/// `short_description_html` and `is_short_description_html_truncated` of the events feed that
/// webhooks leave out.
pub(crate) fn payload(tx: &Tx, git: &Git, r: &Release) -> Result<Map<String, Value>, ApiError> {
    let urls = Urls::new(tx.config(), "");
    let mut release = serde_json::to_value(render(tx, &urls, r)?)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let repo = tx
        .table::<Repos>()
        .get(r.repo_id)
        .ok_or_else(ApiError::not_found)?;
    let owner = tx
        .table::<Accounts>()
        .get(repo.owner_id)
        .ok_or_else(ApiError::not_found)?;
    let place = Place {
        web: &tx.config().web_url,
        owner: &owner.login,
        repo: &repo.name,
        tag: &r.tag_name,
    };
    let references = References { tx, git, repo };
    let (short, truncated) =
        markdown::short_description(r.body.as_deref().unwrap_or_default(), &place, &references);
    if let Some(fields) = release.as_object_mut() {
        fields.insert("short_description_html".to_owned(), Value::from(short));
        fields.insert(
            "is_short_description_html_truncated".to_owned(),
            Value::from(truncated),
        );
    }
    Ok(Map::from_iter([("release".to_owned(), release)]))
}

pub(crate) fn visible(tx: &Tx, actor: &Actor, repo: &Arc<Repo>, r: &Release) -> bool {
    !r.draft || hubdouble_auth::authorize(tx, actor, &CONTENTS_WRITE, Target::Repo(repo)).is_ok()
}

const RELEASES: PageLimit = PageLimit {
    results: 10_000,
    lookahead: 0,
    message: "Only the first 10000 results are available.",
    documentation_url: "https://docs.github.com/rest/releases/releases#list-releases",
    before_overflow: false,
};

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let mut releases: Vec<_> = tx
        .table::<Releases>()
        .in_repo(repo.id)
        .filter(|r| visible(tx, ctx.actor(), repo, r))
        .collect();
    releases.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    let Page { page, per_page } = ctx.page_params_within(&RELEASES)?;
    let start = (page - 1).saturating_mul(per_page).min(releases.len());
    let end = start.saturating_add(per_page).min(releases.len());
    let rendered = releases[start..end]
        .iter()
        .map(|r| render(tx, ctx.urls(), r))
        .collect::<Result<Vec<_>, _>>()?;
    let reply = Reply::json(&rendered)?;
    let last = releases.len().div_ceil(per_page).max(1);
    match ctx.link_header(page, last) {
        Some(link) => reply.header(LINK, &link),
        None => Ok(reply),
    }
}

fn by_tag(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let r = tx
        .table::<Releases>()
        .by_tag(repo.id, ctx.param("tag")?)
        .filter(|r| !r.draft)
        .ok_or_else(ApiError::not_found)?;
    Ok(Reply::json(&render(tx, ctx.urls(), r)?)?.modified(modified_at(tx, r)))
}

fn wants_bytes(ctx: &Ctx<'_>) -> bool {
    accept_header(ctx.headers())
        .is_some_and(|a| media_ranges(&a).any(|r| r.media.eq_ignore_ascii_case(OCTET_STREAM)))
}

fn asset(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let a = tx
        .table::<ReleaseAssets>()
        .get(ctx.param_i64("asset_id")?)
        .filter(|a| a.repo_id == repo.id)
        .ok_or_else(ApiError::not_found)?;
    let release = tx
        .table::<Releases>()
        .get(a.release_id)
        .filter(|r| visible(tx, ctx.actor(), repo, r))
        .ok_or_else(ApiError::not_found)?;
    if wants_bytes(ctx) {
        let (base, id) = (&ctx.urls().base, &a.blob_id);
        let expiry = ctx.now().plus_seconds(ASSET_LINK_SECONDS);
        let link = match tx
            .table::<Blobs>()
            .get(id)
            .and_then(|blob| blob.link_signature(id, None, expiry))
        {
            Some(sig) => {
                let se = expiry.to_string().replace(':', "%3A");
                format!("{base}/_blobs/{id}?sp=r&se={se}&sig={sig}")
            }
            None => format!("{base}/_blobs/{id}"),
        };
        return Reply::redirect(&link);
    }
    let uploader = Some(SimpleUser::new(
        ctx.urls(),
        tx.table::<Accounts>().author(a.uploader_id),
    ));
    Reply::json(&render::ReleaseAsset::new(
        ctx.urls(),
        a,
        &crate::full_name(tx, repo)?,
        &url_tag(release),
        uploader,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetSeed {
    #[serde(default)]
    id: Option<i64>,
    name: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseSeed {
    #[serde(default)]
    id: Option<i64>,
    repository: String,
    tag_name: String,
    #[serde(default)]
    target_commitish: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    assets: Vec<AssetSeed>,
}

fn sha256(data: &[u8]) -> String {
    let mut out = String::with_capacity(71);
    out.push_str("sha256:");
    for b in Sha256::digest(data) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

const MAX_BODY_CHARS: usize = 125_000;

pub(crate) fn check_body(body: Option<&str>) -> Result<(), ApiError> {
    match body {
        Some(body) if body.chars().nth(MAX_BODY_CHARS).is_some() => Err(ApiError::unprocessable(
            "Validation Failed",
        )
        .with_error(FieldError {
            resource: "Release".to_owned(),
            field: "body".to_owned(),
            code: "custom".to_owned(),
            message: Some(format!(
                "body is too long (maximum is {MAX_BODY_CHARS} characters)"
            )),
            value: None,
        })),
        _ => Ok(()),
    }
}

pub(crate) fn ensure_tag(
    tx: &mut TxMut<'_>,
    git: &Git,
    repo: &Repo,
    sender: i64,
    tag: &str,
    target: &str,
) -> Result<(), ApiError> {
    let name = format!("refs/tags/{tag}");
    match git.resolve_ref(tx, repo.id, &name) {
        Ok(_) => return Ok(()),
        Err(GitError::NotFound) => {}
        Err(e) => return Err(e.into()),
    }
    let bad = || ApiError::unprocessable(format!("target_commitish {target} is not a commit"));
    let id = match target.parse::<ObjectId>() {
        Ok(id) => id,
        Err(_) => git.resolve_ref(tx, repo.id, target).map_err(|_| bad())?,
    };
    let commit = git.peel_to_commit(tx, repo.id, id).map_err(|_| bad())?;
    git.update_ref(tx, repo.id, sender, &name, None, Some(commit), false)?;
    Ok(())
}

pub(crate) struct NewAsset {
    pub(crate) id: i64,
    pub(crate) repo_id: i64,
    pub(crate) release_id: i64,
    pub(crate) name: String,
    pub(crate) label: Option<String>,
    pub(crate) content_type: String,
    pub(crate) uploader_id: i64,
}

pub(crate) fn store_asset(
    tx: &mut TxMut<'_>,
    a: NewAsset,
    data: Bytes,
    now: Timestamp,
) -> Result<ReleaseAsset, ApiError> {
    let blob_id = uuid::Uuid::new_v4().to_string();
    let size = i64::try_from(data.len()).unwrap_or(i64::MAX);
    let digest = sha256(&data);
    tx.table_mut::<Blobs>().insert(
        blob_id.clone(),
        Blob {
            content_type: a.content_type.clone(),
            data,
            link_key: Some(uuid::Uuid::new_v4().to_string().into()),
            cdn: true,
        },
    );
    let asset = ReleaseAsset {
        id: a.id,
        node_id: node_id::entity(node_id::RELEASE_ASSET, a.id),
        repo_id: a.repo_id,
        release_id: a.release_id,
        name: a.name,
        label: a.label,
        content_type: a.content_type,
        size,
        digest: Some(digest),
        download_count: 0,
        state: AssetState::Uploaded,
        uploader_id: a.uploader_id,
        blob_id,
        created_at: now,
        updated_at: now,
    };
    tx.table_mut::<ReleaseAssets>().insert(asset.clone())?;
    Ok(asset)
}

/// Removes the asset and the blob that holds its bytes.
pub(crate) fn remove_asset(tx: &mut TxMut<'_>, asset: &ReleaseAsset) {
    tx.table_mut::<ReleaseAssets>().remove(asset.id);
    tx.table_mut::<Blobs>().remove(&asset.blob_id);
}

/// The time of the last asset removal of each release that still exists, by release ID, with
/// its repository: the change that no remaining row records.
#[derive(Clone, Default)]
pub(crate) struct AssetRemovals(HashMap<i64, (i64, Timestamp)>);

impl Table for AssetRemovals {}

impl AssetRemovals {
    fn of(&self, release_id: i64) -> Option<Timestamp> {
        self.0.get(&release_id).map(|(_, at)| *at)
    }

    pub(crate) fn rows(&self, repo_id: i64) -> usize {
        self.0.values().filter(|(r, _)| *r == repo_id).count()
    }
}

/// Records that an asset of `asset.release_id` went at `now`.
pub(crate) fn record_removal(tx: &mut TxMut<'_>, asset: &ReleaseAsset, now: Timestamp) {
    tx.table_mut::<AssetRemovals>()
        .get_mut()
        .0
        .insert(asset.release_id, (asset.repo_id, now));
}

/// Forgets the removals of a deleted release.
pub(crate) fn forget_removals(tx: &mut TxMut<'_>, release_id: i64) {
    if tx.table::<AssetRemovals>().0.contains_key(&release_id) {
        tx.table_mut::<AssetRemovals>()
            .get_mut()
            .0
            .remove(&release_id);
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget_repo(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted
        && tx.table::<AssetRemovals>().rows(repo.id) > 0
    {
        tx.table_mut::<AssetRemovals>()
            .get_mut()
            .0
            .retain(|_, (r, _)| *r != repo.id);
    }
    Ok(())
}

fn release_kind(ctx: &mut SeedCtx<'_>, v: Value) -> Result<(), ApiError> {
    let s: ReleaseSeed = crate::admin::decode(v)?;
    let repo = crate::admin::repo_by_full_name(&ctx.tx, &s.repository)?;
    let author = match &s.author {
        Some(login) => {
            ctx.tx
                .table::<Accounts>()
                .by_login(login)
                .ok_or_else(|| ApiError::unprocessable(format!("no account {login}")))?
                .id
        }
        None => repo.owner_id,
    };
    if s.tag_name.is_empty() {
        return Err(ApiError::unprocessable("tag_name is empty"));
    }
    check_body(s.body.as_deref())?;
    let target = s
        .target_commitish
        .unwrap_or_else(|| repo.default_branch.clone());
    if !s.draft {
        ensure_tag(&mut ctx.tx, ctx.git, &repo, author, &s.tag_name, &target)?;
    }
    let id = s.id.unwrap_or_else(|| ctx.tx.next_id());
    let now = ctx.clock.now();
    let created_at =
        crate::release_writes::commit_date(&ctx.tx, ctx.git, &repo, (&s.tag_name, &target), now);
    let release = Release {
        id,
        node_id: node_id::entity(node_id::RELEASE, id),
        repo_id: repo.id,
        tag_name: s.tag_name,
        target_commitish: target,
        name: s.name,
        body: s.body,
        draft: s.draft,
        prerelease: s.prerelease,
        author_id: author,
        created_at,
        published_at: (!s.draft).then_some(now),
        updated_at: now,
    };
    ctx.tx.table_mut::<Releases>().insert(release.clone())?;
    for a in s.assets {
        let asset = NewAsset {
            id: a.id.unwrap_or_else(|| ctx.tx.next_id()),
            repo_id: repo.id,
            release_id: id,
            name: a.name,
            label: a.label,
            content_type: a.content_type.unwrap_or_else(|| OCTET_STREAM.to_owned()),
            uploader_id: author,
        };
        store_asset(&mut ctx.tx, asset, Bytes::from(a.content.into_bytes()), now)?;
    }
    crate::release_writes::written(&mut ctx.tx, repo.id, now);
    if !release.draft {
        if !release.prerelease {
            crate::release_writes::clear_mark(&mut ctx.tx, repo.id);
        }
        let p = payload(&ctx.tx, ctx.git, &release)?;
        crate::emit(&mut ctx.tx, "release", "published", repo.id, author, p);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::sha256;

    #[test]
    fn digests_are_githubs_sha256_form() {
        assert_eq!(
            sha256(b"abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
