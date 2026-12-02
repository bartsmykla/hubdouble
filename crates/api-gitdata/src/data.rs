use std::sync::Arc;

use http::StatusCode;
use http::header::LOCATION;
use hubdouble_auth::Actor;
use hubdouble_git::{
    Commit, EntryMode, Git, GitError, ObjectData, ObjectId, ObjectKind, Tag, TreeEntry,
    check_tree_depth,
};
use hubdouble_model::{ApiError, Timestamp};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::Tx;
use serde::{Deserialize, Deserializer, Serialize};

use crate::common::{
    GitPerson, Links, ObjectLink, ParentLink, Verification, accepts, decode_base64, kind_name,
    object_node_id, parse_oid, sender, signature_of, unprocessable, wrapped_base64,
};
use crate::refs::RefObject;
use crate::tree_edit::{Leaves, build, flatten};
use crate::tree_view::{entry_kind, render_tree};

pub(crate) const RAW: &str = "application/vnd.github.raw; charset=utf-8";

#[derive(Deserialize)]
struct NewBlob {
    content: String,
    #[serde(default)]
    encoding: Option<String>,
}

#[derive(Serialize)]
struct ShortBlob {
    url: String,
    sha: ObjectId,
}

pub(crate) fn create_blob(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let body: NewBlob = ctx.body()?;
    let data = match body.encoding.as_deref().unwrap_or("utf-8") {
        "utf-8" | "utf8" => body.content.into_bytes(),
        "base64" => decode_base64(&body.content)
            .ok_or_else(|| unprocessable("Blob", "content", "content is not valid Base64"))?,
        _ => {
            return Err(unprocessable(
                "Blob",
                "encoding",
                "encoding must be utf-8 or base64",
            ));
        }
    };
    let links = Links::of(ctx)?;
    let repo = ctx.repo()?.id;
    let sha = ctx.git().write_blob(ctx.tx(), repo, &data)?;
    let url = links.object(ObjectKind::Blob, sha);
    Reply::json(&ShortBlob {
        url: url.clone(),
        sha,
    })?
    .status(StatusCode::CREATED)
    .header(LOCATION, &url)
}

#[derive(Serialize)]
struct Blob {
    sha: ObjectId,
    node_id: String,
    size: usize,
    url: String,
    content: String,
    encoding: &'static str,
}

fn object_param(ctx: &Ctx<'_>, name: &str) -> Result<(ObjectId, ObjectData), ApiError> {
    let id = parse_oid(ctx.param(name)?).ok_or_else(ApiError::not_found)?;
    let object = ctx.git().object(ctx.tx(), ctx.repo()?.id, id)?;
    Ok((id, object.data))
}

pub(crate) fn get_blob(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let text = ctx.param("file_sha")?;
    if text.len() != 40 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ApiError::unprocessable(
            "The sha parameter must be exactly 40 characters and contain only [0-9a-f].",
        ));
    }
    let (sha, ObjectData::Blob(data)) = object_param(ctx, "file_sha")? else {
        return Err(ApiError::not_found());
    };
    if accepts(ctx, "raw") {
        let binary = data.iter().take(8000).any(|&b| b == 0);
        let media = if binary {
            "application/octet-stream"
        } else {
            "text/plain; charset=utf-8"
        };
        return Ok(Reply::raw(media, data.to_vec()));
    }
    let repo = ctx.repo()?.id;
    Reply::json(&Blob {
        sha,
        node_id: object_node_id(ObjectKind::Blob, repo, sha),
        size: data.len(),
        url: Links::of(ctx)?.object(ObjectKind::Blob, sha),
        content: wrapped_base64(&data),
        encoding: "base64",
    })
}

pub(crate) fn tree_of(
    git: &Git,
    tx: &Tx,
    repo: i64,
    rev: &str,
) -> Result<(ObjectId, Arc<[TreeEntry]>), GitError> {
    let object = git.expression(tx, repo, rev)?;
    if let ObjectData::Tree(entries) = object.data {
        return Ok((object.id, entries));
    }
    if rev.contains(':') {
        return Err(GitError::WrongKind);
    }
    let root = git.expression(tx, repo, &format!("{rev}:"))?;
    match root.data {
        ObjectData::Tree(entries) => Ok((root.id, entries)),
        _ => Err(GitError::WrongKind),
    }
}

pub(crate) fn get_tree(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let rev = ctx.param("tree_sha")?;
    let (id, entries) = tree_of(ctx.git(), ctx.tx(), ctx.repo()?.id, rev).map_err(|e| match e {
        GitError::WrongKind => ApiError::unprocessable(
            "Invalid object requested. SHA must identify a commit or a tree.",
        ),
        _ => ApiError::not_found(),
    })?;
    let recursive = ctx.query().get("recursive").is_some();
    Reply::json(&render_tree(ctx, id, entries, recursive)?)
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[expect(
    clippy::option_option,
    reason = "an absent sha, a null sha (delete the path) and a sha are three requests"
)]
struct NewTreeEntry {
    path: String,
    mode: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "present")]
    sha: Option<Option<String>>,
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize)]
struct NewTree {
    tree: Vec<NewTreeEntry>,
    #[serde(default)]
    base_tree: Option<String>,
}

fn parse_mode(mode: &str) -> Option<EntryMode> {
    Some(match mode {
        "100644" => EntryMode::File,
        "100755" => EntryMode::Executable,
        "120000" => EntryMode::Symlink,
        "040000" | "40000" => EntryMode::Tree,
        "160000" => EntryMode::Submodule,
        _ => return None,
    })
}

fn holds(leaves: &Leaves, path: &str) -> bool {
    let below = format!("{path}/");
    leaves.contains_key(path)
        || leaves
            .range(below.clone()..)
            .next()
            .is_some_and(|(p, _)| p.starts_with(&below))
}

fn clear(leaves: &mut Leaves, path: &str) {
    let below = format!("{path}/");
    leaves.retain(|p, _| p != path && !p.starts_with(&below));
    let mut at = path;
    while let Some((parent, _)) = at.rsplit_once('/') {
        leaves.remove(parent);
        at = parent;
    }
}

fn path_directories(path: &str) -> Option<usize> {
    let mut components = 0;
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        components += 1;
    }
    Some(components - 1)
}

pub(crate) fn create_tree(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let body: NewTree = ctx.body()?;
    let repo = ctx.repo()?.id;
    let (git, tx) = (ctx.git(), ctx.tx());
    let mut leaves = Leaves::new();
    if let Some(base) = &body.base_tree {
        let base = parse_oid(base)
            .ok_or_else(|| unprocessable("Tree", "base_tree", "base_tree is not a valid tree"))?;
        flatten(git, tx, repo, "", 0, base, &mut leaves)
            .map_err(|_| unprocessable("Tree", "base_tree", "base_tree is not a valid tree"))?;
    }
    for e in body.tree {
        let bad = |field: &str| unprocessable("Tree", field, &format!("tree.{field} is invalid"));
        let directories = path_directories(&e.path).ok_or_else(|| bad("path"))?;
        let mode = parse_mode(&e.mode).ok_or_else(|| bad("mode"))?;
        let depth = directories + usize::from(mode == EntryMode::Tree);
        check_tree_depth(depth).map_err(|_| bad("path"))?;
        if e.kind
            .as_deref()
            .is_some_and(|k| k != kind_name(entry_kind(mode)))
        {
            return Err(bad("type"));
        }
        match (e.sha, e.content) {
            (Some(Some(_)), Some(_)) => return Err(bad("content")),
            (Some(None), _) => {
                if !holds(&leaves, &e.path) {
                    return Err(bad("sha"));
                }
                clear(&mut leaves, &e.path);
            }
            (None, Some(content)) => {
                let id = git.write_blob(tx, repo, content.as_bytes())?;
                clear(&mut leaves, &e.path);
                leaves.insert(e.path, (mode, id));
            }
            (Some(Some(sha)), None) => {
                let id = parse_oid(&sha).ok_or_else(|| bad("sha"))?;
                clear(&mut leaves, &e.path);
                if mode == EntryMode::Submodule {
                    leaves.insert(e.path, (mode, id));
                    continue;
                }
                let kind = git
                    .object(tx, repo, id)
                    .map_err(|_| bad("sha"))?
                    .data
                    .kind();
                match (kind, mode) {
                    (ObjectKind::Tree, EntryMode::Tree) => {
                        flatten(git, tx, repo, &e.path, depth, id, &mut leaves)
                            .map_err(|_| bad("path"))?;
                    }
                    (ObjectKind::Blob, m) if m != EntryMode::Tree => {
                        leaves.insert(e.path, (mode, id));
                    }
                    _ => return Err(bad("sha")),
                }
            }
            (None, None) => return Err(bad("sha")),
        }
    }
    let id = build(git, tx, repo, &leaves)?;
    let ObjectData::Tree(entries) = git.object(tx, repo, id)?.data else {
        return Err(ApiError::internal("a written tree is not a tree"));
    };
    let tree = render_tree(ctx, id, entries, false)?;
    Reply::json(&tree)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &tree.url)
}

#[derive(Serialize)]
pub(crate) struct GitCommit {
    sha: ObjectId,
    node_id: String,
    url: String,
    html_url: String,
    author: GitPerson,
    committer: GitPerson,
    message: String,
    tree: ObjectLink,
    parents: Vec<ParentLink>,
    verification: Verification,
}

impl GitCommit {
    pub fn new(git: &Git, repo: i64, links: &Links, id: ObjectId, c: &Commit) -> GitCommit {
        GitCommit {
            sha: id,
            node_id: object_node_id(ObjectKind::Commit, repo, id),
            url: links.object(ObjectKind::Commit, id),
            html_url: format!("{}/commit/{id}", links.web),
            author: (&c.author).into(),
            committer: (&c.committer).into(),
            message: c.message.clone(),
            tree: ObjectLink {
                sha: c.tree,
                url: links.object(ObjectKind::Tree, c.tree),
            },
            parents: c
                .parents
                .iter()
                .map(|p| ParentLink {
                    sha: *p,
                    url: links.object(ObjectKind::Commit, *p),
                    html_url: format!("{}/commit/{p}", links.web),
                })
                .collect(),
            verification: Verification::of_commit(git, repo, id, c),
        }
    }
}

pub(crate) fn get_git_commit(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (id, ObjectData::Commit(c)) = object_param(ctx, "commit_sha")? else {
        return Err(ApiError::not_found());
    };
    let links = Links::of(ctx)?;
    Ok(
        Reply::json(&GitCommit::new(ctx.git(), ctx.repo()?.id, &links, id, &c))?
            .modified(c.committer.time),
    )
}

#[derive(Deserialize)]
#[expect(
    clippy::option_option,
    reason = "an absent field, a null and a value are three requests"
)]
struct NewPerson {
    #[serde(default, deserialize_with = "present")]
    name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    email: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    date: Option<Option<String>>,
}

impl NewPerson {
    fn validate(&self, outer: &mut Schema, required: bool) {
        let mut schema = Schema::default();
        for (value, name) in [(&self.name, "name"), (&self.email, "email")] {
            let value = value.as_ref().map(Option::as_ref);
            if required {
                schema.string(value, name);
            } else {
                schema.optional(value, name, "a string");
            }
        }
        if let Some(d) = schema.optional(self.date.as_ref().map(Option::as_ref), "date", "a string")
            && (Timestamp::parse(d).is_err() || zone_minutes(d).is_none())
        {
            schema.nulls.push(format!("{d} is not a valid date-time."));
        }
        outer.nest(schema);
    }

    fn signature(
        &self,
        now: Timestamp,
        resource: &str,
        field: &str,
        fallback: Option<&hubdouble_git::Signature>,
    ) -> Result<hubdouble_git::Signature, ApiError> {
        let given_name = given_or(self.name.as_ref(), fallback.map(|f| f.name.as_str()))?;
        let given_email = given_or(self.email.as_ref(), fallback.map(|f| f.email.as_str()))?;
        let date = self.date.as_ref().and_then(Option::as_deref);
        let (time, offset_minutes) = match date {
            Some(d) => Timestamp::parse(d)
                .ok()
                .filter(|_| real_day(d) && d.get(17..19) != Some("60"))
                .zip(zone_minutes(d))
                .ok_or_else(|| {
                    unprocessable(
                        resource,
                        field,
                        &format!("{field}.date is not a valid date"),
                    )
                })?,
            None => (now, 0),
        };
        if !(0..=LAST_SECOND).contains(&time.unix()) {
            return Err(unprocessable(
                resource,
                field,
                &format!("{field}.date is not a valid date"),
            ));
        }
        let (name, email) = (
            given_name.trim_matches(crud),
            given_email.trim_matches(crud),
        );
        if [given_name, given_email]
            .iter()
            .any(|s| s.contains(['<', '>', '\0']))
            || [name, email]
                .iter()
                .any(|s| s.is_empty() || s.contains('\n'))
        {
            return Err(unprocessable(
                resource,
                field,
                &format!("{field} name and email cannot be empty or hold <, >, a newline or a NUL"),
            ));
        }
        Ok(hubdouble_git::Signature {
            name: name.to_owned(),
            email: email.to_owned(),
            time,
            offset_minutes,
        })
    }
}

fn given_or<'a>(
    value: Option<&'a Option<String>>,
    other: Option<&'a str>,
) -> Result<&'a str, ApiError> {
    match value {
        Some(Some(value)) => Ok(value),
        _ => other.ok_or_else(|| ApiError::internal("a person was not validated")),
    }
}

fn crud(c: char) -> bool {
    c <= ' ' || matches!(c, ',' | ':' | ';' | '<' | '>' | '"' | '\\' | '\'')
}

const LAST_SECOND: i64 = 253_402_300_799;

fn caller(account: &hubdouble_model::Account, now: Timestamp) -> hubdouble_git::Signature {
    let clean = |text: &str| -> String {
        let text = text.split('\0').next().unwrap_or_default();
        text.trim_matches(crud)
            .chars()
            .filter(|c| !matches!(c, '\n' | '<' | '>' | '\0'))
            .collect()
    };
    let mut signature = signature_of(account, now);
    signature.name = clean(&signature.name);
    if signature.name.is_empty() {
        signature.name.clone_from(&account.login);
    }
    signature.email = clean(&signature.email);
    if signature.email.is_empty() {
        signature.email = format!("{}+{}@users.noreply.github.com", account.id, account.login);
    }
    signature
}

fn real_day(date: &str) -> bool {
    let number = |range: std::ops::Range<usize>| date.get(range)?.parse::<u32>().ok();
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=last).contains(&day)
}

fn zone_minutes(date: &str) -> Option<i32> {
    if date.ends_with(['Z', 'z']) {
        return Some(0);
    }
    let zone = date.get(date.len().checked_sub(6)?..)?;
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i32 = zone.get(1..3)?.parse().ok()?;
    let minutes: i32 = zone.get(4..6)?.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 60 + minutes))
}

#[derive(Deserialize)]
#[expect(
    clippy::option_option,
    reason = "an absent person, a null and a person are three requests"
)]
struct NewCommit {
    #[serde(default, deserialize_with = "present")]
    message: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    tree: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    parents: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "present")]
    author: Option<Option<Object<NewPerson>>>,
    #[serde(default, deserialize_with = "present")]
    committer: Option<Option<Object<NewPerson>>>,
    #[serde(default, deserialize_with = "present")]
    signature: Option<Option<String>>,
}

pub(crate) fn create_git_commit(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Object(body) = ctx.body::<Object<NewCommit>>()?;
    let mut schema = Schema::default();
    let message = schema.string(body.message, "message");
    let tree_sha = schema.string(body.tree, "tree");
    let author = schema.object(body.author, "author").map(|Object(p)| p);
    let committer = schema
        .object(body.committer, "committer")
        .map(|Object(p)| p);
    let given_parents = schema.optional(body.parents, "parents", "an array");
    let given_signature = schema.optional(body.signature, "signature", "a string");
    for (p, required) in [(&author, true), (&committer, false)] {
        if let Some(p) = p {
            p.validate(&mut schema, required);
        }
    }
    schema.check()?;
    let (message, tree_sha) = (checked(message)?, checked(tree_sha)?);
    let given_parents = given_parents.unwrap_or_default();
    let repo = ctx.repo()?.id;
    let (git, tx) = (ctx.git(), ctx.tx());
    let kind_of = |sha: &str| {
        parse_oid(sha).and_then(|id| Some((id, git.object(tx, repo, id).ok()?.data.kind())))
    };
    let Some((tree, ObjectKind::Tree)) = kind_of(&tree_sha) else {
        return Err(unprocessable("Commit", "tree", "Tree SHA does not exist"));
    };
    let mut parents = Vec::with_capacity(given_parents.len());
    for p in &given_parents {
        match kind_of(p) {
            Some((id, ObjectKind::Commit)) => parents.push(id),
            _ => {
                return Err(unprocessable(
                    "Commit",
                    "parents",
                    "Parent SHA does not exist or is not a commit object",
                ));
            }
        }
    }
    let now = ctx.now();
    let signature = given_signature.filter(|s| !s.is_empty());
    let web_flow = matches!(ctx.actor(), Actor::Installation { .. })
        && author.is_none()
        && committer.is_none()
        && signature.is_none();
    let author = match &author {
        Some(p) => p.signature(now, "Commit", "author", None)?,
        None => caller(sender(ctx.actor())?, now),
    };
    let committer = match &committer {
        Some(p) => p.signature(now, "Commit", "committer", Some(&author))?,
        None => author.clone(),
    };
    let mut commit = Commit {
        tree,
        parents,
        author,
        committer,
        message,
        gpg_signature: signature,
    };
    if web_flow {
        git.sign(&mut commit)?;
    }
    let id = git.write_commit(tx, repo, &commit)?;
    let links = Links::of(ctx)?;
    let commit = GitCommit::new(git, repo, &links, id, &commit);
    Reply::json(&commit)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &commit.url)
}

#[derive(Serialize)]
struct GitTag {
    node_id: String,
    tag: String,
    sha: ObjectId,
    url: String,
    message: String,
    tagger: GitPerson,
    object: RefObject,
    verification: Verification,
}

fn render_tag(ctx: &Ctx<'_>, id: ObjectId, t: &Tag, scanned: bool) -> Result<GitTag, ApiError> {
    let links = Links::of(ctx)?;
    let repo = ctx.repo()?.id;
    let tagger = t
        .tagger
        .clone()
        .unwrap_or_else(hubdouble_git::Signature::seed);
    let (message, start) = match &t.gpg_signature {
        Some(s) => (format!("{}{s}", t.message), Some(t.message.len())),
        None if scanned => (t.message.clone(), None),
        None => (t.message.clone(), signature_start(&t.message)),
    };
    let verification = match start {
        None => Verification::unsigned(),
        Some(i) => {
            let signed = Tag {
                target: t.target,
                target_kind: t.target_kind,
                name: t.name.clone(),
                tagger: t.tagger.clone(),
                message: message[..i].to_owned(),
                gpg_signature: None,
            };
            let payload = ctx.git().tag_payload(&signed)?;
            Verification {
                verified: false,
                reason: hubdouble_git::SignatureState::UnknownKey.as_str(),
                signature: Some(message[i..].to_owned()),
                payload: Some(String::from_utf8_lossy(&payload).into_owned()),
                verified_at: None,
            }
        }
    };
    Ok(GitTag {
        node_id: object_node_id(ObjectKind::Tag, repo, id),
        tag: t.name.clone(),
        sha: id,
        url: links.object(ObjectKind::Tag, id),
        message,
        tagger: (&tagger).into(),
        object: RefObject {
            kind: kind_name(t.target_kind),
            sha: t.target,
            url: links.object(t.target_kind, t.target),
        },
        verification,
    })
}

const SIGNATURE_STARTS: [&str; 4] = [
    "-----BEGIN PGP SIGNATURE-----",
    "-----BEGIN PGP MESSAGE-----",
    "-----BEGIN SSH SIGNATURE-----",
    "-----BEGIN SIGNED MESSAGE-----",
];

/// Where the signature of a tag message starts: the last line that opens a PGP, SSH or X.509
/// signature, as git's `parse_signed_buffer` finds it.
#[must_use]
pub fn signature_start(message: &str) -> Option<usize> {
    std::iter::once(0)
        .chain(message.match_indices('\n').map(|(i, _)| i + 1))
        .rfind(|&i| SIGNATURE_STARTS.iter().any(|s| message[i..].starts_with(s)))
}

struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Fields<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Fields<T> {
            type Value = Object<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Object<T>, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(Fields(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
#[expect(
    clippy::option_option,
    reason = "an absent field, a null and a value are three requests"
)]
struct NewTag {
    #[serde(default, deserialize_with = "present")]
    tag: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    message: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    object: Option<Option<String>>,
    #[serde(default, rename = "type", deserialize_with = "present")]
    kind: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    tagger: Option<Option<Object<NewPerson>>>,
}

#[derive(Default)]
struct Schema {
    missing: Vec<&'static str>,
    nulls: Vec<String>,
    nested: Vec<String>,
}

#[expect(
    clippy::option_option,
    reason = "an absent field, a null and a value are three requests"
)]
impl Schema {
    fn string<T>(&mut self, value: Option<Option<T>>, name: &'static str) -> Option<T> {
        self.field(value, name, "a string")
    }

    fn object<T>(&mut self, value: Option<Option<T>>, name: &'static str) -> Option<T> {
        self.optional(value, name, "an object")
    }

    fn optional<T>(&mut self, value: Option<Option<T>>, name: &str, kind: &str) -> Option<T> {
        match value {
            Some(None) => {
                self.null(name, kind);
                None
            }
            Some(Some(value)) => Some(value),
            None => None,
        }
    }

    fn field<T>(&mut self, value: Option<Option<T>>, name: &'static str, kind: &str) -> Option<T> {
        match value {
            Some(Some(value)) => Some(value),
            Some(None) => {
                self.null(name, kind);
                None
            }
            None => {
                self.missing.push(name);
                None
            }
        }
    }

    fn null(&mut self, name: &str, kind: &str) {
        self.nulls
            .push(format!("For 'properties/{name}', nil is not {kind}."));
    }

    fn member(&mut self, value: &str, members: &[&str]) {
        if !members.contains(&value) {
            let names: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
            self.nulls.push(format!(
                "{value} is not a member of [{}].",
                names.join(", ")
            ));
        }
    }

    fn nest(&mut self, inner: Schema) {
        self.nested.extend(inner.lines());
    }

    fn lines(mut self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.nulls.len() + self.nested.len() + 1);
        if !self.missing.is_empty() {
            self.missing.sort_unstable();
            let verb = if self.missing.len() == 1 {
                "wasn't"
            } else {
                "weren't"
            };
            lines.push(format!(
                "\"{}\" {verb} supplied.",
                self.missing.join("\", \"")
            ));
        }
        lines.append(&mut self.nulls);
        lines.append(&mut self.nested);
        lines
    }

    fn check(self) -> Result<(), ApiError> {
        let lines = self.lines();
        if lines.is_empty() {
            return Ok(());
        }
        Err(ApiError::unprocessable(format!(
            "Invalid request.\n\n{}",
            lines.join("\n")
        )))
    }
}

fn checked<T>(value: Option<T>) -> Result<T, ApiError> {
    value.ok_or_else(|| ApiError::internal("a checked field is absent"))
}

pub(crate) fn create_tag(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let Object(body) = ctx.body::<Object<NewTag>>()?;
    let mut schema = Schema::default();
    let name = schema.string(body.tag, "tag");
    let message = schema.string(body.message, "message");
    let object = schema.string(body.object, "object");
    let types = ["commit", "tree", "blob"];
    if matches!(body.kind, Some(None)) {
        schema.member("", &types);
    }
    let kind = schema.string(body.kind, "type");
    let given = schema.object(body.tagger, "tagger").map(|Object(p)| p);
    if let Some(kind) = &kind {
        schema.member(kind, &types);
    }
    if let Some(p) = &given {
        p.validate(&mut schema, true);
    }
    schema.check()?;
    let (name, message, object, kind) = (
        checked(name)?,
        checked(message)?,
        checked(object)?,
        checked(kind)?,
    );
    let repo = ctx.repo()?.id;
    if !ctx.git().has_refs(ctx.tx(), repo) {
        return Err(ApiError::conflict("Git Repository is empty."));
    }
    let target_kind = match kind.as_str() {
        "commit" => ObjectKind::Commit,
        "tree" => ObjectKind::Tree,
        _ => ObjectKind::Blob,
    };
    let missing = || unprocessable("Tag", "object", "Object does not exist");
    let target = parse_oid(&object).ok_or_else(missing)?;
    let now = ctx.now();
    let tagger = match &given {
        Some(p) => p.signature(now, "Tag", "tagger", None)?,
        None => caller(sender(ctx.actor())?, now),
    };
    let mut message = message;
    let gpg_signature = signature_start(&message).map(|i| message.split_off(i));
    let tag = Tag {
        target,
        target_kind,
        name,
        tagger: Some(tagger),
        message,
        gpg_signature,
    };
    let id = ctx
        .git()
        .write_tag(ctx.tx(), repo, &tag)
        .map_err(|e| match e {
            GitError::NotFound | GitError::BadObjectId => missing(),
            GitError::WrongKind => {
                unprocessable("Tag", "type", "type does not match the kind of the object")
            }
            GitError::Invalid(_) => unprocessable("Tag", "tag", "tag is not a valid tag name"),
            other => other.into(),
        })?;
    if tag.name == "HEAD" || tag.name.starts_with('-') {
        return Err(unprocessable("Tag", "tag", "tag is not a valid tag name"));
    }
    let tag = render_tag(ctx, id, &tag, true)?;
    Reply::json(&tag)?
        .status(StatusCode::CREATED)
        .header(LOCATION, &tag.url)
}

pub(crate) fn get_tag(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let (id, ObjectData::Tag(t)) = object_param(ctx, "tag_sha")? else {
        return Err(ApiError::not_found());
    };
    Reply::json(&render_tag(ctx, id, &t, false)?)
}
