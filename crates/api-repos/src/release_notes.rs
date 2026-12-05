use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use hubdouble_admin::Registrar;
use hubdouble_git::{Git, ObjectData, ObjectId};
use hubdouble_model::{ApiError, Issue, Release, Repo, Timestamp};
use hubdouble_rest::{Ctx, Reply};
use hubdouble_store::{Accounts, Issues, Labels, Releases, Tx};
use serde::{Deserialize, Deserializer, Serialize};

use crate::release_writes::{tag_commit, target_commit};
use crate::releases::CONTENTS_WRITE;

const DOCS: &str =
    "https://docs.github.com/rest/releases/releases#generate-release-notes-content-for-a-release";
const CONFIG_PATHS: [&str; 2] = [".github/release.yml", ".github/release.yaml"];

pub(crate) fn register(r: &mut Registrar<'_>) {
    r.rest
        .handle("repos/generate-release-notes", CONTENTS_WRITE, handle);
}

/// What the notes describe: the release of `tag`, made at `target` when the tag does not
/// exist yet, since `previous`.
pub(crate) struct Ask<'a> {
    pub(crate) tag: &'a str,
    pub(crate) target: Option<&'a str>,
    pub(crate) previous: Option<&'a str>,
    pub(crate) configuration: Option<&'a str>,
}

#[derive(Serialize)]
pub(crate) struct Notes {
    pub(crate) name: String,
    pub(crate) body: String,
}

#[derive(Deserialize)]
struct Body {
    tag_name: Option<String>,
    target_commitish: Option<String>,
    previous_tag_name: Option<String>,
    configuration_file_path: Option<String>,
}

fn handle(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    crate::invitations::object_body(ctx)?;
    let b: Body = ctx.body()?;
    let tag = b.tag_name.ok_or_else(|| {
        ApiError::unprocessable("Invalid request.\n\n\"tag_name\" wasn't supplied.").with_docs(DOCS)
    })?;
    let ask = Ask {
        tag: &tag,
        target: b.target_commitish.as_deref(),
        previous: b.previous_tag_name.as_deref(),
        configuration: b.configuration_file_path.as_deref(),
    };
    Reply::json(&generate(ctx.tx(), ctx.git(), ctx.repo()?, &ask)?)
}

fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Labels {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<Labels>::deserialize(d)? {
        Some(Labels::One(label)) => vec![label],
        Some(Labels::Many(labels)) => labels,
        None => Vec::new(),
    })
}

#[derive(Deserialize, Default)]
struct Config {
    #[serde(default)]
    changelog: Changelog,
}

#[derive(Deserialize, Default)]
struct Changelog {
    #[serde(default)]
    exclude: Exclude,
    #[serde(default)]
    categories: Vec<Category>,
}

#[derive(Deserialize, Default)]
struct Exclude {
    #[serde(default, deserialize_with = "one_or_many")]
    labels: Vec<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    authors: Vec<String>,
}

#[derive(Deserialize)]
struct Category {
    title: String,
    #[serde(default, deserialize_with = "one_or_many")]
    labels: Vec<String>,
    #[serde(default)]
    exclude: Exclude,
}

impl Exclude {
    fn excludes(&self, pull: &Pull<'_>) -> bool {
        self.authors.iter().any(|a| a == pull.author)
            || pull.labels.iter().any(|l| self.labels.contains(l))
    }
}

impl Category {
    fn takes(&self, pull: &Pull<'_>) -> bool {
        let labelled = self
            .labels
            .iter()
            .any(|l| l == "*" || pull.labels.contains(l));
        labelled && !self.exclude.excludes(pull)
    }
}

/// The release notes configuration on the default branch, with the path it was read from.
fn config(tx: &Tx, git: &Git, repo: &Repo, path: Option<&str>) -> (Config, Option<String>) {
    let read = |path: &str| match git.expression(tx, repo.id, &format!("HEAD:{path}")) {
        Ok(object) => match object.data {
            ObjectData::Blob(bytes) => std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| serde_saphyr::from_str::<Config>(text).ok())
                .map(|c| (c, Some(path.to_owned()))),
            _ => None,
        },
        Err(_) => None,
    };
    match path {
        Some(path) => read(path),
        None => CONFIG_PATHS.iter().find_map(|p| read(p)),
    }
    .unwrap_or_default()
}

struct Pull<'a> {
    issue: &'a Arc<Issue>,
    author: &'a str,
    labels: Vec<String>,
}

fn merged(issue: &Issue) -> Option<(Timestamp, Option<&str>)> {
    issue
        .pull
        .as_ref()
        .and_then(|p| p.merged_at.map(|at| (at, p.merge_commit_sha.as_deref())))
}

/// A tag name as a URL path: each segment escaped, so a `#` or `?` that git allows in a tag
/// stays in the path, with the `/` between segments kept.
fn ref_path(tag: &str) -> String {
    tag.split('/')
        .map(hubdouble_render::escape)
        .collect::<Vec<_>>()
        .join("/")
}

/// GitHub's mention of an account in release notes: a bot's login without `[bot]`.
fn handle_of(login: &str) -> &str {
    login.strip_suffix("[bot]").unwrap_or(login)
}

fn previous_release(
    tx: &Tx,
    git: &Git,
    repo: &Repo,
    (tag, head): (&str, ObjectId),
) -> Result<Option<(String, ObjectId)>, ApiError> {
    let mut found: Option<(&Arc<Release>, ObjectId)> = None;
    for release in tx.table::<Releases>().in_repo(repo.id) {
        if release.draft || release.tag_name == tag {
            continue;
        }
        let Some(commit) = tag_commit(tx, git, repo, &release.tag_name) else {
            continue;
        };
        if commit == head || !git.is_ancestor(tx, repo.id, commit, head)? {
            continue;
        }
        let newer = found.as_ref().is_none_or(|(best, _)| {
            release
                .created_at
                .cmp(&best.created_at)
                .then_with(|| crate::version_order(&release.tag_name, &best.tag_name))
                .then(release.id.cmp(&best.id))
                .is_gt()
        });
        if newer {
            found = Some((release, commit));
        }
    }
    Ok(found.map(|(r, c)| (r.tag_name.clone(), c)))
}

/// The name and body that GitHub generates for a release of `ask.tag`: the pull requests
/// merged between the previous release and the release's commit, grouped by the categories of
/// the repository's release notes configuration on the default branch, the first pull request
/// of each new contributor, and the link to the full changelog.
///
/// # Errors
///
/// `404` when neither the tag nor the target names a commit, or the previous tag does not
/// exist.
pub(crate) fn generate(tx: &Tx, git: &Git, repo: &Repo, ask: &Ask<'_>) -> Result<Notes, ApiError> {
    let head = match tag_commit(tx, git, repo, ask.tag) {
        Some(commit) => commit,
        None => target_commit(tx, git, repo, ask.target.unwrap_or(&repo.default_branch))
            .ok_or_else(|| ApiError::not_found().with_docs(DOCS))?,
    };
    let previous = match ask.previous {
        Some(tag) => Some((
            tag.to_owned(),
            tag_commit(tx, git, repo, tag).ok_or_else(|| ApiError::not_found().with_docs(DOCS))?,
        )),
        None => previous_release(tx, git, repo, (ask.tag, head))?,
    };
    let others: Vec<ObjectId> = previous.iter().map(|(_, c)| *c).collect();
    let commits: HashSet<String> = git
        .exclusive_commits(tx, repo.id, head, &others)?
        .into_iter()
        .map(|(id, _)| id.to_string())
        .collect();
    let accounts = tx.table::<Accounts>();
    let labels = tx.table::<Labels>();
    let mut first: HashMap<i64, (Timestamp, i64)> = HashMap::new();
    let mut pulls: Vec<Pull<'_>> = Vec::new();
    for issue in tx.table::<Issues>().in_repo(repo.id) {
        let Some((at, sha)) = merged(issue) else {
            continue;
        };
        let key = (at, issue.number);
        first
            .entry(issue.user_id)
            .and_modify(|f| *f = (*f).min(key))
            .or_insert(key);
        if sha.is_some_and(|s| commits.contains(s)) {
            pulls.push(Pull {
                issue,
                author: &accounts.author(issue.user_id).login,
                labels: issue
                    .label_ids
                    .iter()
                    .filter_map(|id| labels.get(*id).map(|l| l.name.clone()))
                    .collect(),
            });
        }
    }
    pulls.sort_by_key(|p| (merged(p.issue).map(|(at, _)| at), p.issue.number));
    let owner = crate::owner(tx, repo)?;
    let site = format!("{}/{}/{}", tx.config().web_url, owner.login, repo.name);
    let line = |p: &Pull<'_>| {
        format!(
            "* {} by @{} in {site}/pull/{}\n",
            p.issue.title,
            handle_of(p.author),
            p.issue.number
        )
    };
    let (c, read_from) = config(tx, git, repo, ask.configuration);
    let shown: Vec<&Pull<'_>> = pulls
        .iter()
        .filter(|p| !c.changelog.exclude.excludes(p))
        .collect();
    let mut body = String::new();
    let source = read_from.map(|path| (path, repo.default_branch.as_str()));
    let listed = write_changes(&mut body, (&c, source), &shown, &line);
    let newcomers: Vec<String> = shown
        .iter()
        .filter(|p| listed.contains(&p.issue.id))
        .filter(|p| {
            let key = merged(p.issue).map(|(at, _)| (at, p.issue.number));
            key.is_some() && first.get(&p.issue.user_id).copied() == key
        })
        .map(|p| {
            format!(
                "* @{} made their first contribution in {site}/pull/{}\n",
                handle_of(p.author),
                p.issue.number
            )
        })
        .collect();
    if !newcomers.is_empty() {
        body.push_str("## New Contributors\n");
        body.extend(newcomers);
        body.push('\n');
    }
    let tag = ref_path(ask.tag);
    match &previous {
        Some((before, _)) => {
            let before = ref_path(before);
            let _ = write!(body, "**Full Changelog**: {site}/compare/{before}...{tag}");
        }
        None => {
            let _ = write!(body, "**Full Changelog**: {site}/commits/{tag}");
        }
    }
    Ok(Notes {
        name: ask.tag.to_owned(),
        body,
    })
}

fn write_changes(
    body: &mut String,
    (c, source): (&Config, Option<(String, &str)>),
    shown: &[&Pull<'_>],
    line: &dyn Fn(&Pull<'_>) -> String,
) -> HashSet<i64> {
    let mut listed = HashSet::new();
    if let Some((path, branch)) = source {
        let _ = write!(
            body,
            "<!-- Release notes generated using configuration in {path} at {branch} -->\n\n"
        );
    }
    if c.changelog.categories.is_empty() {
        if !shown.is_empty() {
            body.push_str("## What's Changed\n");
            for p in shown {
                body.push_str(&line(p));
                listed.insert(p.issue.id);
            }
            body.push('\n');
        }
    } else {
        let mut groups: Vec<Vec<&Pull<'_>>> = vec![Vec::new(); c.changelog.categories.len()];
        for p in shown {
            if let Some(i) = c.changelog.categories.iter().position(|cat| cat.takes(p)) {
                groups[i].push(p);
            }
        }
        if groups.iter().any(|g| !g.is_empty()) {
            body.push_str("## What's Changed\n");
            for (category, group) in c.changelog.categories.iter().zip(&groups) {
                if group.is_empty() {
                    continue;
                }
                let _ = writeln!(body, "### {}", category.title);
                for p in group {
                    body.push_str(&line(p));
                    listed.insert(p.issue.id);
                }
            }
            body.push('\n');
        }
    }
    listed
}

#[cfg(test)]
mod tests {
    use super::{handle_of, ref_path};

    #[test]
    fn a_tag_keeps_its_slashes_and_escapes_what_ends_a_path() {
        assert_eq!(ref_path("release/v2#candidate"), "release/v2%23candidate");
        assert_eq!(ref_path("v2.106.0"), "v2.106.0");
    }

    #[test]
    fn a_bot_is_mentioned_without_its_suffix() {
        assert_eq!(handle_of("dependabot[bot]"), "dependabot");
        assert_eq!(handle_of("octocat"), "octocat");
    }
}
