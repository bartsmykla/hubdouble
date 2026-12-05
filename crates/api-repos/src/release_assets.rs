use std::sync::Arc;

use http::StatusCode;
use hubdouble_admin::Registrar;
use hubdouble_model::{ApiError, FieldError, ReleaseAsset};
use hubdouble_render::{self as render, SimpleUser};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, ReleaseAssets, Releases};
use serde::Deserialize;

use crate::CONTENTS;
use crate::invitations::{paged, sender};
use crate::release_writes::find;
use crate::releases::{
    CONTENTS_WRITE, NewAsset, OCTET_STREAM, assets_of, record_removal, remove_asset, store_asset,
    url_tag, visible,
};

const DOCS: &str = "https://docs.github.com/rest/releases/assets";
const MAX_ASSETS: usize = 1000;

pub(crate) fn register(r: &mut Registrar<'_>) {
    let rest = &mut *r.rest;
    rest.handle("repos/list-release-assets", CONTENTS, list);
    rest.handle("repos/upload-release-asset", CONTENTS_WRITE, upload);
    rest.handle("repos/update-release-asset", CONTENTS_WRITE, update);
    rest.handle("repos/delete-release-asset", CONTENTS_WRITE, delete);
}

/// The name that GitHub gives an uploaded file: each character other than an ASCII letter,
/// digit, `-`, `_`, `+` or `.` becomes `.`, a run of dots becomes one, and leading and
/// trailing dots go; a base name before the last `.` that keeps nothing but had characters
/// other than dots becomes `default`, so `국제요정 상담소.exe` is `default.exe`.
pub(crate) fn asset_name(raw: &str) -> String {
    let (stem, extension) = match raw.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (raw, None),
    };
    let mut name = cleaned(stem);
    if name.is_empty() && stem.chars().any(|c| c != '.') {
        name.push_str("default");
    }
    if let Some(extension) = extension.map(cleaned).filter(|e| !e.is_empty()) {
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&extension);
    }
    name
}

fn cleaned(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for c in part.chars() {
        let c = if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.') {
            c
        } else {
            '.'
        };
        if c == '.' && out.ends_with('.') {
            continue;
        }
        out.push(c);
    }
    out.trim_matches('.').to_owned()
}

fn asset_error(field: &str, code: &str, message: Option<&str>, anchor: &str) -> ApiError {
    ApiError::unprocessable("Validation Failed")
        .with_error(FieldError {
            resource: "ReleaseAsset".to_owned(),
            field: field.to_owned(),
            code: code.to_owned(),
            message: message.map(str::to_owned),
            value: None,
        })
        .with_docs(format!("{DOCS}#{anchor}"))
}

fn rendered(
    ctx: &Ctx<'_>,
    asset: &ReleaseAsset,
    tag: &str,
) -> Result<render::ReleaseAsset, ApiError> {
    let tx = ctx.tx();
    let uploader = Some(SimpleUser::new(
        ctx.urls(),
        tx.table::<Accounts>().author(asset.uploader_id),
    ));
    Ok(render::ReleaseAsset::new(
        ctx.urls(),
        asset,
        &crate::full_name(tx, ctx.repo()?)?,
        tag,
        uploader,
    ))
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let release = find(ctx)?;
    let assets: Vec<Arc<ReleaseAsset>> = assets_of(ctx.tx(), release.id)
        .into_iter()
        .cloned()
        .collect();
    let segment = url_tag(&release);
    paged(ctx, &assets, |a| rendered(ctx, a, &segment))
}

fn upload(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    const ANCHOR: &str = "upload-a-release-asset";
    let release = find(ctx)?;
    let name = asset_name(ctx.query().get("name").unwrap_or_default());
    if name.is_empty() {
        return Err(ApiError::unprocessable("Invalid name for request")
            .with_docs(format!("{DOCS}#{ANCHOR}")));
    }
    let label = Some(ctx.query().get("label").unwrap_or_default().to_owned());
    let held = ctx.tx().table::<ReleaseAssets>().children(release.id);
    let mut count = 0;
    for asset in held {
        if asset.name == name {
            return Err(asset_error("name", "already_exists", None, ANCHOR));
        }
        count += 1;
    }
    if count >= MAX_ASSETS {
        return Err(asset_error(
            "file_count",
            "custom",
            Some("file_count limited to 1000 assets per release"),
            ANCHOR,
        ));
    }
    let content_type = ctx
        .header("content-type")
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(OCTET_STREAM)
        .to_owned();
    let data = ctx.raw_body().clone();
    let by = sender(ctx)?.id;
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    let asset = NewAsset {
        id: tx.next_id(),
        repo_id: release.repo_id,
        release_id: release.id,
        name,
        label,
        content_type,
        uploader_id: by,
    };
    let asset = store_asset(tx, asset, data, now)?;
    Ok(Reply::json(&rendered(ctx, &asset, &url_tag(&release))?)?.status(StatusCode::CREATED))
}

fn held(ctx: &Ctx<'_>) -> Result<(Arc<ReleaseAsset>, String), ApiError> {
    let repo = ctx.repo()?;
    let tx = ctx.tx();
    let asset = ctx
        .param_i64("asset_id")
        .ok()
        .and_then(|id| tx.table::<ReleaseAssets>().get(id))
        .filter(|a| a.repo_id == repo.id)
        .cloned()
        .ok_or_else(ApiError::not_found)?;
    let release = tx
        .table::<Releases>()
        .get(asset.release_id)
        .filter(|r| visible(tx, ctx.actor(), repo, r))
        .ok_or_else(ApiError::not_found)?;
    Ok((asset, url_tag(release)))
}

#[derive(Deserialize)]
struct Edit {
    name: Option<String>,
    label: Option<String>,
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    const ANCHOR: &str = "update-a-release-asset";
    crate::invitations::object_body(ctx)?;
    let e: Edit = ctx.body()?;
    let (old, tag) = held(ctx)?;
    let mut new = ReleaseAsset::clone(&old);
    if let Some(raw) = e.name {
        let name = asset_name(&raw);
        if name.is_empty() {
            return Err(asset_error("name", "invalid", None, ANCHOR));
        }
        let taken = ctx
            .tx()
            .table::<ReleaseAssets>()
            .children(old.release_id)
            .any(|a| a.id != old.id && a.name == name);
        if taken {
            return Err(asset_error("name", "already_exists", None, ANCHOR));
        }
        new.name = name;
    }
    if let Some(label) = e.label {
        new.label = Some(label);
    }
    if new != *old {
        new.updated_at = ctx.now();
        ctx.tx_mut()?
            .table_mut::<ReleaseAssets>()
            .replace(new.clone())?;
    }
    Reply::json(&rendered(ctx, &new, &tag)?)
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (asset, _) = held(ctx)?;
    let now = ctx.now();
    let tx = ctx.tx_mut()?;
    remove_asset(tx, &asset);
    record_removal(tx, &asset, now);
    Ok(Reply::empty())
}

#[cfg(test)]
mod tests {
    use super::asset_name;

    #[test]
    fn special_characters_become_dots_and_edge_dots_go() {
        assert_eq!(
            asset_name("gh_2.106.0_linux_amd64.tar.gz"),
            "gh_2.106.0_linux_amd64.tar.gz"
        );
        assert_eq!(asset_name("my file (1).zip"), "my.file.1.zip");
        assert_eq!(asset_name(".hidden."), "hidden");
        assert_eq!(asset_name("..."), "");
    }

    #[test]
    fn a_base_name_that_keeps_nothing_becomes_default() {
        assert_eq!(asset_name("국제요정 상담소.exe"), "default.exe");
        assert_eq!(asset_name("국제요정"), "default");
    }
}
