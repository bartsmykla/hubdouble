use std::collections::HashMap;
use std::sync::Arc;

use http::StatusCode;
use http::header::LOCATION;
use hubdouble_admin::Registrar;
use hubdouble_api_gitdata::branch_rules::{Before, push_violations, refusal, tag_violations};
use hubdouble_auth::{Actor, Target, authorize};
use hubdouble_git::{EntryMode, Git, GitError, ObjectData, ObjectId};
use hubdouble_model::{
    ApiError, FieldError, Grant, Release, Repo, Requirement, Scope, Timestamp, TokenKind, node_id,
};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Deleted, ReleaseAssets, Releases, Table, Tx, TxMut};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::CONTENTS;
use crate::invitations::sender;
use crate::releases::{
    CONTENTS_WRITE, check_body, forget_removals, modified_at, payload, remove_asset, render,
    visible,
};

const DOCS: &str = "https://docs.github.com/rest/releases/releases";

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.store.register_table::<LatestReleases>().on_delete(forget);
    let rest = &mut *r.rest;
    rest.handle("repos/create-release", CONTENTS_WRITE, create);
    rest.handle("repos/get-release", CONTENTS, get);
    rest.handle("repos/get-latest-release", CONTENTS, latest);
    rest.handle("repos/update-release", CONTENTS_WRITE, update);
    rest.handle("repos/delete-release", CONTENTS_WRITE, delete);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MakeLatest {
    True,
    False,
    Legacy,
}

/// The release that each repository marked as its latest with `make_latest: true`, and the
/// releases written with `make_latest: false`, which the creation-date order passes over.
/// A repository without a mark takes its latest release by that order (`legacy`). `written`
/// holds the time of each repository's last release write, which may change which release is
/// the latest without changing that release.
#[derive(Clone, Default)]
pub(crate) struct LatestReleases {
    marked: HashMap<i64, i64>,
    passed_over: HashMap<i64, i64>,
    written: HashMap<i64, Timestamp>,
}

impl Table for LatestReleases {}

impl LatestReleases {
    pub(crate) fn rows(&self, repo_id: i64) -> usize {
        usize::from(self.marked.contains_key(&repo_id))
            + usize::from(self.written.contains_key(&repo_id))
            + self.passed_over.values().filter(|r| **r == repo_id).count()
    }
}

fn written(tx: &mut TxMut<'_>, repo_id: i64, now: Timestamp) {
    tx.table_mut::<LatestReleases>()
        .get_mut()
        .written
        .insert(repo_id, now);
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a deletion subscriber returns a Result"
)]
fn forget(tx: &mut TxMut<'_>, deleted: &Deleted) -> Result<(), ApiError> {
    if let Deleted::Repo(repo) = deleted
        && tx.table::<LatestReleases>().rows(repo.id) > 0
    {
        let mut table = tx.table_mut::<LatestReleases>();
        let latest = table.get_mut();
        latest.marked.remove(&repo.id);
        latest.written.remove(&repo.id);
        latest.passed_over.retain(|_, r| *r != repo.id);
    }
    Ok(())
}

fn mark_latest(tx: &mut TxMut<'_>, release: &Release, make: MakeLatest) {
    let (repo, id) = (release.repo_id, release.id);
    let now = tx.table::<LatestReleases>();
    let unchanged = match make {
        MakeLatest::True => {
            now.marked.get(&repo) == Some(&id) && !now.passed_over.contains_key(&id)
        }
        MakeLatest::False => {
            now.marked.get(&repo) != Some(&id) && now.passed_over.contains_key(&id)
        }
        MakeLatest::Legacy => !now.marked.contains_key(&repo) && !now.passed_over.contains_key(&id),
    };
    if unchanged {
        return;
    }
    let mut table = tx.table_mut::<LatestReleases>();
    let latest = table.get_mut();
    match make {
        MakeLatest::True => {
            latest.marked.insert(repo, id);
            latest.passed_over.remove(&id);
        }
        MakeLatest::False => {
            if latest.marked.get(&repo) == Some(&id) {
                latest.marked.remove(&repo);
            }
            latest.passed_over.insert(id, repo);
        }
        MakeLatest::Legacy => {
            latest.marked.remove(&repo);
            latest.passed_over.remove(&id);
        }
    }
}

fn forget_release(tx: &mut TxMut<'_>, release: &Release) {
    let now = tx.table::<LatestReleases>();
    if now.marked.get(&release.repo_id) != Some(&release.id)
        && !now.passed_over.contains_key(&release.id)
    {
        return;
    }
    let mut table = tx.table_mut::<LatestReleases>();
    let latest = table.get_mut();
    if latest.marked.get(&release.repo_id) == Some(&release.id) {
        latest.marked.remove(&release.repo_id);
    }
    latest.passed_over.remove(&release.id);
}

/// The latest release of the repository: the one marked with `make_latest: true` while it is
/// published and not a prerelease, else the published full release with the latest
/// `created_at`, then the higher version, that no `make_latest: false` passed over.
pub(crate) fn latest_release(tx: &Tx, repo_id: i64) -> Option<&Arc<Release>> {
    let releases = tx.table::<Releases>();
    let table = tx.table::<LatestReleases>();
    let full = |r: &Release| !r.draft && !r.prerelease;
    if let Some(r) = table
        .marked
        .get(&repo_id)
        .and_then(|id| releases.get(*id))
        .filter(|r| full(r))
    {
        return Some(r);
    }
    releases
        .in_repo(repo_id)
        .filter(|r| full(r) && !table.passed_over.contains_key(&r.id))
        .max_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| crate::version_order(&a.tag_name, &b.tag_name))
                .then(a.id.cmp(&b.id))
        })
}

#[derive(Deserialize)]
struct Edit {
    tag_name: Option<String>,
    target_commitish: Option<String>,
    name: Option<String>,
    body: Option<String>,
    draft: Option<bool>,
    prerelease: Option<bool>,
    make_latest: Option<MakeLatest>,
    discussion_category_name: Option<String>,
    generate_release_notes: Option<bool>,
}

fn release_error(field: &str, code: &str, message: Option<&str>) -> FieldError {
    FieldError {
        resource: "Release".to_owned(),
        field: field.to_owned(),
        code: code.to_owned(),
        message: message.map(str::to_owned),
        value: None,
    }
}

fn validation(errors: Vec<FieldError>, anchor: &str) -> ApiError {
    errors
        .into_iter()
        .fold(
            ApiError::unprocessable("Validation Failed"),
            ApiError::with_error,
        )
        .with_docs(format!("{DOCS}#{anchor}"))
}

fn tag_taken(anchor: &str) -> ApiError {
    validation(
        vec![release_error("tag_name", "already_exists", None)],
        anchor,
    )
}

/// hubdouble has no discussions, so every category name is one that the repository lacks,
/// which the pinned description answers with `404`.
fn refuse_discussion(category: Option<&str>, anchor: &str) -> Result<(), ApiError> {
    match category {
        Some(_) => Err(ApiError::not_found().with_docs(format!("{DOCS}#{anchor}"))),
        None => Ok(()),
    }
}

/// The date that GitHub gives a release as `created_at`: the tagger date of an annotated tag,
/// else the committer date of the release's commit, or `now` while neither the tag nor the
/// target names a commit.
pub(crate) fn commit_date(
    tx: &Tx,
    git: &Git,
    repo: &Repo,
    (tag, target): (&str, &str),
    now: Timestamp,
) -> Timestamp {
    let tagged = git
        .resolve_ref(tx, repo.id, &format!("refs/tags/{tag}"))
        .ok()
        .filter(|_| !tag.is_empty())
        .and_then(|id| git.object(tx, repo.id, id).ok());
    if let Some(ObjectData::Tag(t)) = tagged.map(|o| o.data)
        && let Some(tagger) = &t.tagger
    {
        return tagger.time;
    }
    let commit = tag_commit(tx, git, repo, tag).or_else(|| target_commit(tx, git, repo, target));
    match commit.map(|id| git.object(tx, repo.id, id).map(|o| o.data)) {
        Some(Ok(ObjectData::Commit(c))) => c.committer.time,
        _ => now,
    }
}

/// The commit that `target` names in the repository: a full commit SHA, or a branch.
pub(crate) fn target_commit(tx: &Tx, git: &Git, repo: &Repo, target: &str) -> Option<ObjectId> {
    let id = match target.parse::<ObjectId>() {
        Ok(id) => id,
        Err(_) => git
            .resolve_ref(tx, repo.id, &format!("refs/heads/{target}"))
            .ok()?,
    };
    git.peel_to_commit(tx, repo.id, id).ok()
}

/// The commit that the tag peels to, when the tag exists.
pub(crate) fn tag_commit(tx: &Tx, git: &Git, repo: &Repo, tag: &str) -> Option<ObjectId> {
    if tag.is_empty() {
        return None;
    }
    let id = git
        .resolve_ref(tx, repo.id, &format!("refs/tags/{tag}"))
        .ok()?;
    git.peel_to_commit(tx, repo.id, id).ok()
}

struct TagWrite<'a> {
    repo: &'a Arc<Repo>,
    tag: &'a str,
    target: &'a str,
    published: bool,
    anchor: &'a str,
}

const WRITE_WORKFLOWS: Requirement = Requirement {
    any_of: &[Grant::write("workflows")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &["workflow"],
};

/// Refuses with the documented `404` a release whose target commit adds or modifies a file
/// under `.github/workflows` against the default branch, when the actor may not write
/// workflows. The docs of create and update apply it to the target whether or not the tag
/// exists. A classic or OAuth token passes when a branch already holds each such file at the
/// same path with the same contents, as the OAuth scope docs say for the `workflow` scope and
/// as the ref API does; an App gets no such exception.
fn check_workflows(tx: &Tx, git: &Git, actor: &Actor, w: &TagWrite<'_>) -> Result<(), ApiError> {
    let Some(commit) = target_commit(tx, git, w.repo, w.target) else {
        return Ok(());
    };
    let head = git.resolve_ref(tx, w.repo.id, "HEAD").ok();
    let mut written = Vec::new();
    written_workflows(tx, git, w.repo.id, (head, commit), WORKFLOWS, &mut written)?;
    if written.is_empty() {
        return Ok(());
    }
    match authorize(tx, actor, &WRITE_WORKFLOWS, Target::Repo(w.repo)) {
        Ok(()) => return Ok(()),
        Err(e) if e.status == 403 => {}
        Err(e) => return Err(e),
    }
    let scoped = matches!(actor, Actor::User { token, .. }
        if token.kind == TokenKind::Personal || token.app_id.is_none());
    let tips: Vec<ObjectId> = git
        .refs(tx, w.repo.id, "refs/heads/")
        .into_iter()
        .map(|r| r.target)
        .collect();
    let on_a_branch = |(path, id): &(String, ObjectId)| {
        tips.iter().any(|tip| {
            git.expression(tx, w.repo.id, &format!("{tip}:{path}"))
                .is_ok_and(|o| o.id == *id)
        })
    };
    if scoped && written.iter().all(on_a_branch) {
        return Ok(());
    }
    Err(ApiError::not_found().with_docs(format!("{DOCS}#{}", w.anchor)))
}

const WORKFLOWS: &str = ".github/workflows";

/// Collects into `out` each file under `path` of `target` that `base` lacks or holds with
/// other contents, the "adds or modifies" of the release docs, with its blob; a file that only
/// `base` holds does not count.
fn written_workflows(
    tx: &Tx,
    git: &Git,
    repo: i64,
    (base, target): (Option<ObjectId>, ObjectId),
    path: &str,
    out: &mut Vec<(String, ObjectId)>,
) -> Result<(), ApiError> {
    let entries = match git.expression(tx, repo, &format!("{target}:{path}")) {
        Ok(object) => match object.data {
            ObjectData::Tree(entries) => entries,
            _ => return Ok(()),
        },
        Err(GitError::NotFound | GitError::WrongKind) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries.iter() {
        let inner = format!("{path}/{}", entry.name);
        if entry.mode == EntryMode::Tree {
            written_workflows(tx, git, repo, (base, target), &inner, out)?;
            continue;
        }
        let held = base.map(|b| git.expression(tx, repo, &format!("{b}:{inner}")));
        match held {
            Some(Ok(object)) if object.id == entry.id => {}
            Some(Ok(_) | Err(GitError::NotFound | GitError::WrongKind)) | None => {
                out.push((inner, entry.id));
            }
            Some(Err(e)) => return Err(e.into()),
        }
    }
    Ok(())
}

/// The commit at which a release must make its tag now: `None` when the tag exists or the
/// release stays a draft. Refuses, as GitHub does, a tag name that git refuses and a target
/// that is neither a branch nor a commit, and, for a tag that it makes, the tag and push rules
/// of the repository.
fn tag_to_make(
    tx: &Tx,
    git: &Git,
    actor: &Actor,
    w: &TagWrite<'_>,
) -> Result<Option<ObjectId>, ApiError> {
    let name = format!("refs/tags/{}", w.tag);
    let formed = !w.tag.is_empty() && Git::valid_ref_name(&name);
    if formed && git.resolve_ref(tx, w.repo.id, &name).is_ok() {
        return Ok(None);
    }
    let commit = if formed {
        target_commit(tx, git, w.repo, w.target)
    } else {
        None
    };
    let mut errors = Vec::new();
    if w.published && commit.is_none() {
        errors.push(release_error(
            "tag_name",
            "custom",
            Some("tag_name is not a valid tag"),
        ));
    }
    if !formed {
        errors.push(release_error(
            "tag_name",
            "custom",
            Some("tag_name is not well-formed"),
        ));
    }
    if w.published && commit.is_none() {
        errors.push(release_error(
            "",
            "custom",
            Some("Published releases must have a valid tag"),
        ));
    }
    if formed && commit.is_none() {
        errors.push(release_error("target_commitish", "invalid", None));
    }
    if !errors.is_empty() {
        return Err(validation(errors, w.anchor));
    }
    let Some(commit) = commit.filter(|_| w.published) else {
        return Ok(None);
    };
    let state = (&**w.repo, Before::Now);
    let mut violations = tag_violations(tx, git, actor, state, w.tag, (None, Some(commit)))?;
    for v in push_violations(tx, git, actor, state, &name, (None, Some(commit)))? {
        if !violations.contains(&v) {
            violations.push(v);
        }
    }
    if !violations.is_empty() {
        return Err(refusal(422, &violations, &format!("{DOCS}#{}", w.anchor)));
    }
    Ok(Some(commit))
}

fn make_tag(
    tx: &mut TxMut<'_>,
    git: &Git,
    (repo, sender): (i64, i64),
    tag: &str,
    commit: Option<ObjectId>,
) -> Result<(), ApiError> {
    if let Some(commit) = commit {
        let name = format!("refs/tags/{tag}");
        git.update_ref(tx, repo, sender, &name, None, Some(commit), false)?;
    }
    Ok(())
}

fn send(
    tx: &mut TxMut<'_>,
    git: &Git,
    release: &Release,
    (action, sender): (&'static str, i64),
    changes: Option<Map<String, Value>>,
) -> Result<(), ApiError> {
    let mut p = payload(tx, git, release)?;
    if let Some(changes) = changes {
        p.insert("changes".to_owned(), Value::Object(changes));
    }
    crate::emit(tx, "release", action, release.repo_id, sender, p);
    Ok(())
}

fn send_published(
    tx: &mut TxMut<'_>,
    git: &Git,
    release: &Release,
    sender: i64,
) -> Result<(), ApiError> {
    send(tx, git, release, ("published", sender), None)?;
    let kind = if release.prerelease {
        "prereleased"
    } else {
        "released"
    };
    send(tx, git, release, (kind, sender), None)
}

fn created(ctx: &Ctx<'_>, release: &Release) -> Result<Reply, ApiError> {
    let rendered = render(ctx.tx(), ctx.urls(), release)?;
    let location = rendered.url.clone();
    Reply::json(&rendered)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &location)
}

fn create(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    const ANCHOR: &str = "create-a-release";
    crate::invitations::object_body(ctx)?;
    let e: Edit = ctx.body()?;
    let tag = e.tag_name.ok_or_else(|| {
        ApiError::unprocessable("Invalid request.\n\n\"tag_name\" wasn't supplied.")
            .with_docs(format!("{DOCS}#{ANCHOR}"))
    })?;
    check_body(e.body.as_deref())?;
    refuse_discussion(e.discussion_category_name.as_deref(), ANCHOR)?;
    let repo = ctx.repo()?.clone();
    let by = sender(ctx)?.id;
    if ctx.tx().table::<Releases>().by_tag(repo.id, &tag).is_some() {
        return Err(tag_taken(ANCHOR));
    }
    let draft = e.draft.unwrap_or(false);
    let target = e
        .target_commitish
        .unwrap_or_else(|| repo.default_branch.clone());
    let write = TagWrite {
        repo: &repo,
        tag: &tag,
        target: &target,
        published: !draft,
        anchor: ANCHOR,
    };
    let commit = tag_to_make(ctx.tx(), ctx.git(), ctx.actor(), &write)?;
    check_workflows(ctx.tx(), ctx.git(), ctx.actor(), &write)?;
    let (name, body) = if e.generate_release_notes == Some(true) {
        let ask = crate::release_notes::Ask {
            tag: &tag,
            target: Some(&target),
            previous: None,
            configuration: None,
        };
        let notes = crate::release_notes::generate(ctx.tx(), ctx.git(), &repo, &ask)?;
        let body = match e.body {
            Some(given) if !given.is_empty() => format!("{given}\n\n{}", notes.body),
            _ => notes.body,
        };
        (Some(e.name.unwrap_or(notes.name)), Some(body))
    } else {
        (e.name, e.body)
    };
    check_body(body.as_deref())?;
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    make_tag(tx, git, (repo.id, by), &tag, commit)?;
    let created_at = commit_date(tx, git, &repo, (&tag, &target), now);
    let id = tx.next_id();
    let release = Release {
        id,
        node_id: node_id::entity(node_id::RELEASE, id),
        repo_id: repo.id,
        tag_name: tag,
        target_commitish: target,
        name,
        body,
        draft,
        prerelease: e.prerelease.unwrap_or(false),
        author_id: by,
        created_at,
        published_at: (!draft).then_some(now),
        updated_at: now,
    };
    tx.table_mut::<Releases>().insert(release.clone())?;
    written(tx, repo.id, now);
    if !release.draft && !release.prerelease {
        mark_latest(tx, &release, e.make_latest.unwrap_or(MakeLatest::True));
    }
    send(tx, git, &release, ("created", by), None)?;
    if !release.draft {
        send_published(tx, git, &release, by)?;
    }
    created(ctx, &release)
}

/// The release that the `release_id` of the path names in the repository, when the actor
/// may see it: a draft only with write access.
pub(crate) fn find(ctx: &Ctx<'_>) -> Result<Arc<Release>, ApiError> {
    let repo = ctx.repo()?;
    let id = ctx
        .param_i64("release_id")
        .map_err(|_| ApiError::not_found())?;
    ctx.tx()
        .table::<Releases>()
        .get(id)
        .filter(|r| r.repo_id == repo.id && visible(ctx.tx(), ctx.actor(), repo, r))
        .cloned()
        .ok_or_else(ApiError::not_found)
}

fn get(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let release = find(ctx)?;
    let at = modified_at(ctx.tx(), &release);
    Ok(Reply::json(&render(ctx.tx(), ctx.urls(), &release)?)?.modified(at))
}

fn latest(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let repo = ctx.repo()?;
    let release = latest_release(ctx.tx(), repo.id).ok_or_else(ApiError::not_found)?;
    let written = ctx
        .tx()
        .table::<LatestReleases>()
        .written
        .get(&repo.id)
        .copied();
    let at = modified_at(ctx.tx(), release).max(written.unwrap_or_default());
    Ok(Reply::json(&render(ctx.tx(), ctx.urls(), release)?)?.modified(at))
}

fn changes(old: &Release, new: &Release) -> Map<String, Value> {
    let mut out = Map::new();
    if old.name != new.name {
        out.insert(
            "name".to_owned(),
            json!({"from": old.name.clone().unwrap_or_default()}),
        );
    }
    if old.body != new.body {
        out.insert(
            "body".to_owned(),
            json!({"from": old.body.clone().unwrap_or_default()}),
        );
    }
    if old.tag_name != new.tag_name {
        out.insert("tag_name".to_owned(), json!({"from": old.tag_name}));
    }
    out
}

fn update(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    const ANCHOR: &str = "update-a-release";
    crate::invitations::object_body(ctx)?;
    let e: Edit = ctx.body()?;
    let old = find(ctx)?;
    check_body(e.body.as_deref())?;
    refuse_discussion(e.discussion_category_name.as_deref(), ANCHOR)?;
    let repo = ctx.repo()?.clone();
    let by = sender(ctx)?.id;
    let mut new = Release::clone(&old);
    if let Some(name) = e.name {
        new.name = Some(name);
    }
    if let Some(body) = e.body {
        new.body = Some(body);
    }
    if let Some(tag) = e.tag_name {
        new.tag_name = tag;
    }
    if let Some(target) = e.target_commitish {
        new.target_commitish = target;
    }
    if let Some(draft) = e.draft {
        new.draft = draft;
    }
    if let Some(prerelease) = e.prerelease {
        new.prerelease = prerelease;
    }
    if new.tag_name != old.tag_name
        && ctx
            .tx()
            .table::<Releases>()
            .by_tag(repo.id, &new.tag_name)
            .is_some()
    {
        return Err(tag_taken(ANCHOR));
    }
    let moved = new.tag_name != old.tag_name || new.target_commitish != old.target_commitish;
    let write = TagWrite {
        repo: &repo,
        tag: &new.tag_name,
        target: &new.target_commitish,
        published: !new.draft,
        anchor: ANCHOR,
    };
    let commit = if !new.draft || moved {
        tag_to_make(ctx.tx(), ctx.git(), ctx.actor(), &write)?
    } else {
        None
    };
    check_workflows(ctx.tx(), ctx.git(), ctx.actor(), &write)?;
    let edited = new != *old;
    let published = old.draft && !new.draft;
    let unpublished = !old.draft && new.draft;
    let now = ctx.now();
    if published {
        new.published_at = Some(now);
    }
    if unpublished {
        new.published_at = None;
    }
    new.updated_at = now;
    let was_latest = latest_release(ctx.tx(), repo.id).is_some_and(|r| r.id == old.id);
    let (tx, git) = ctx.tx_mut_and_git()?;
    make_tag(tx, git, (repo.id, by), &new.tag_name, commit)?;
    if published || moved {
        let at = (new.tag_name.as_str(), new.target_commitish.as_str());
        new.created_at = commit_date(tx, git, &repo, at, old.created_at);
    }
    tx.table_mut::<Releases>().replace(new.clone())?;
    written(tx, repo.id, now);
    if !new.draft && !new.prerelease {
        let became_full = published || old.prerelease;
        match e.make_latest {
            Some(make) => mark_latest(tx, &new, make),
            None if became_full => mark_latest(tx, &new, MakeLatest::True),
            None => {}
        }
    }
    let is_latest = latest_release(tx, repo.id).is_some_and(|r| r.id == new.id);
    let mut changed = changes(&old, &new);
    if e.make_latest.is_some() && was_latest != is_latest {
        changed.insert("make_latest".to_owned(), json!({"to": is_latest}));
    }
    if published {
        send_published(tx, git, &new, by)?;
    } else if unpublished {
        send(tx, git, &new, ("unpublished", by), None)?;
    } else {
        if edited || changed.contains_key("make_latest") {
            send(tx, git, &new, ("edited", by), Some(changed))?;
        }
        if !new.draft && old.prerelease && !new.prerelease {
            send(tx, git, &new, ("released", by), None)?;
        }
    }
    Reply::json(&render(ctx.tx(), ctx.urls(), &new)?)
}

fn delete(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let release = find(ctx)?;
    let by = sender(ctx)?.id;
    let now = ctx.now();
    let (tx, git) = ctx.tx_mut_and_git()?;
    send(tx, git, &release, ("deleted", by), None)?;
    written(tx, release.repo_id, now);
    let assets: Vec<_> = tx
        .table::<ReleaseAssets>()
        .children(release.id)
        .cloned()
        .collect();
    for asset in &assets {
        remove_asset(tx, asset);
    }
    tx.table_mut::<Releases>().remove(release.id);
    forget_release(tx, &release);
    forget_removals(tx, release.id);
    Ok(Reply::empty())
}
