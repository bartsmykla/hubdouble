use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, LazyLock};

use foldhash::fast::FixedState;

use hubdouble_model::{
    Account, App, CLOSING_KEYWORDS, CheckRun, CheckSuite, Delivery, Environment, Installation,
    Issue, IssueComment, Label, Membership, Pull, Reaction, Release, ReleaseAsset, Repo, Review,
    ReviewComment, ReviewThread, Ruleset, Status, Team, Timestamp, Token, WorkflowJob, WorkflowRun,
};

use crate::blobs::Blobs;
use crate::counters::Counters;
use crate::rows::{Entity, Rows};
use crate::store::{StoreBuilder, Table};

pub type Accounts = Rows<Account>;
pub type Memberships = Rows<Membership>;
pub type Teams = Rows<Team>;
pub type Repos = Rows<Repo>;
pub type Apps = Rows<App>;
pub type Installations = Rows<Installation>;
pub type Tokens = Rows<Token>;
pub type Issues = Rows<Issue>;
pub type IssueComments = Rows<IssueComment>;
pub type Reviews = Rows<Review>;
pub type ReviewComments = Rows<ReviewComment>;
pub type ReviewThreads = Rows<ReviewThread>;
pub type Reactions = Rows<Reaction>;
pub type Labels = Rows<Label>;
pub type Environments = Rows<Environment>;
pub type CheckSuites = Rows<CheckSuite>;
pub type CheckRuns = Rows<CheckRun>;
pub type Statuses = Rows<Status>;
pub type Releases = Rows<Release>;
pub type ReleaseAssets = Rows<ReleaseAsset>;
pub type WorkflowRuns = Rows<WorkflowRun>;
pub type WorkflowJobs = Rows<WorkflowJob>;
pub type Rulesets = Rows<Ruleset>;
pub type Deliveries = Rows<Delivery>;
pub type ActivityEvents = Rows<ActivityEvent>;

pub(crate) fn register_frozen(b: &mut StoreBuilder) {
    b.register_table::<Counters>()
        .register_table::<Blobs>()
        .register_table::<Accounts>()
        .register_table::<Memberships>()
        .register_table::<Teams>()
        .register_table::<Repos>()
        .register_table::<Apps>()
        .register_table::<Installations>()
        .register_table::<Tokens>()
        .register_table::<Issues>()
        .register_table::<IssueComments>()
        .register_table::<Reviews>()
        .register_table::<ReviewComments>()
        .register_table::<ReviewThreads>()
        .register_table::<Reactions>()
        .register_table::<Labels>()
        .register_table::<Environments>()
        .register_table::<CheckSuites>()
        .register_table::<CheckRuns>()
        .register_table::<Statuses>()
        .register_table::<Releases>()
        .register_table::<ReleaseAssets>()
        .register_table::<WorkflowRuns>()
        .register_table::<WorkflowJobs>()
        .register_table::<Rulesets>()
        .register_table::<Deliveries>()
        .register_table::<ActivityEvents>()
        .register_table::<RepoRedirects>();
}

/// The old `owner/name` of each renamed or moved repository, which GitHub keeps to redirect
/// until a repository takes that name again. Matched case-insensitively.
#[derive(Clone, Default)]
pub struct RepoRedirects {
    names: HashMap<String, i64>,
}

impl Table for RepoRedirects {}

impl RepoRedirects {
    #[must_use]
    pub fn get(&self, owner: &str, name: &str) -> Option<i64> {
        self.names.get(&full_name(owner, name)).copied()
    }

    /// Records that `repo_id` was `owner/name`.
    pub fn moved(&mut self, owner: &str, name: &str, repo_id: i64) {
        self.names.insert(full_name(owner, name), repo_id);
    }

    /// Drops the redirect of `owner/name`, as a repository now has that name.
    pub fn claim(&mut self, owner: &str, name: &str) {
        self.names.remove(&full_name(owner, name));
    }

    /// Drops every redirect to a deleted repository.
    pub fn forget(&mut self, repo_id: i64) {
        self.forget_all(|id| id == repo_id);
    }

    pub(crate) fn forget_all(&mut self, gone: impl Fn(i64) -> bool) {
        self.names.retain(|_, id| !gone(*id));
    }
}

fn full_name(owner: &str, name: &str) -> String {
    format!("{owner}/{name}").to_ascii_lowercase()
}

fn pair(a: i64, b: &str) -> String {
    format!("{a}/{}", b.to_ascii_lowercase())
}

impl Entity for Account {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.login.to_ascii_lowercase()]
    }
}

impl Rows<Account> {
    /// Case-insensitive, as GitHub matches logins.
    #[must_use]
    pub fn by_login(&self, login: &str) -> Option<&Arc<Account>> {
        self.by_key(&login.to_ascii_lowercase())
    }

    /// The author with this ID, or GitHub's [`Account::ghost`] when the account was deleted.
    #[must_use]
    pub fn author(&self, id: i64) -> &Arc<Account> {
        self.get(id).unwrap_or(&GHOST)
    }
}

static GHOST: LazyLock<Arc<Account>> = LazyLock::new(|| Arc::new(Account::ghost()));

impl Entity for Membership {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.org_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![format!("{}/{}", self.org_id, self.user_id)]
    }
    /// The member, so that [`Rows::memberships_of`] lists a user's memberships.
    fn references(&self) -> Vec<i64> {
        vec![self.user_id]
    }
    fn same_references(&self, old: &Self) -> bool {
        self.user_id == old.user_id
    }
}

impl Rows<Membership> {
    #[must_use]
    pub fn of(&self, org_id: i64, user_id: i64) -> Option<&Arc<Membership>> {
        self.by_key(&format!("{org_id}/{user_id}"))
    }

    /// The organization memberships of `user_id`, in ID order.
    pub fn memberships_of(
        &self,
        user_id: i64,
    ) -> impl DoubleEndedIterator<Item = &Arc<Membership>> {
        self.referring(user_id)
    }
}

impl Entity for Team {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.org_id)
    }
    /// The parent team, so that the repository index of [`Teams`] is the index of the child
    /// teams, which [`Rows::child_teams`] reads.
    fn repo_id(&self) -> Option<i64> {
        self.parent_id
    }
    fn keys(&self) -> Vec<String> {
        vec![pair(self.org_id, &self.slug)]
    }
    /// The members, so that [`Rows::teams_of`] lists the teams of a user.
    fn references(&self) -> Vec<i64> {
        self.members.iter().map(|m| m.user_id).collect()
    }
    fn same_references(&self, old: &Self) -> bool {
        self.members
            .iter()
            .map(|m| m.user_id)
            .eq(old.members.iter().map(|m| m.user_id))
    }
}

impl Rows<Team> {
    #[must_use]
    pub fn by_slug(&self, org_id: i64, slug: &str) -> Option<&Arc<Team>> {
        self.by_key(&pair(org_id, slug))
    }

    /// The teams whose parent is `team_id`, in ID order.
    pub fn child_teams(&self, team_id: i64) -> impl DoubleEndedIterator<Item = &Arc<Team>> {
        self.in_repo(team_id)
    }

    /// The teams that `user_id` is a direct member of, in ID order.
    pub fn teams_of(&self, user_id: i64) -> impl DoubleEndedIterator<Item = &Arc<Team>> {
        self.referring(user_id)
    }
}

impl Entity for Repo {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.owner_id)
    }
    /// The repository this one forks, so that the repository index of [`Repos`] is the
    /// index of its forks, which [`Rows::forks`] reads.
    fn repo_id(&self) -> Option<i64> {
        self.fork_of
    }
    fn keys(&self) -> Vec<String> {
        vec![pair(self.owner_id, &self.name)]
    }
    /// The collaborators, so that [`Rows::collaborating`] lists the repositories of a
    /// collaborator.
    fn references(&self) -> Vec<i64> {
        self.collaborators.iter().map(|c| c.user_id).collect()
    }
    fn same_references(&self, old: &Self) -> bool {
        self.collaborators
            .iter()
            .map(|c| c.user_id)
            .eq(old.collaborators.iter().map(|c| c.user_id))
    }
}

impl Rows<Repo> {
    /// Case-insensitive, as GitHub matches repository names.
    #[must_use]
    pub fn by_name(&self, owner_id: i64, name: &str) -> Option<&Arc<Repo>> {
        self.by_key(&pair(owner_id, name))
    }

    /// The direct forks of `repo_id`, in ID order, from an index.
    pub fn forks(&self, repo_id: i64) -> impl DoubleEndedIterator<Item = &Arc<Repo>> {
        self.in_repo(repo_id)
    }

    /// The repositories that list `user_id` as a collaborator, in ID order, from an index.
    pub fn collaborating(&self, user_id: i64) -> impl DoubleEndedIterator<Item = &Arc<Repo>> {
        self.referring(user_id)
    }

    /// The number of direct forks of `repo_id`, without walking them.
    #[must_use]
    pub fn fork_count(&self, repo_id: i64) -> usize {
        self.count_in_repo(repo_id)
    }

    /// `repo_id` and every fork below it, at any depth, in ID order: for a root, its whole
    /// network.
    #[must_use]
    pub fn network_below(&self, repo_id: i64) -> Vec<i64> {
        let mut found = vec![repo_id];
        let mut at = 0;
        while let Some(&id) = found.get(at)
            && found.len() <= self.len()
        {
            found.extend(self.ids_in_repo(id));
            at += 1;
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The number of forks below `repo_id` at any depth, as [`Rows::network_below`] lists them
    /// without `repo_id`, from the fork index without listing or sorting them.
    #[must_use]
    pub fn fork_count_below(&self, repo_id: i64) -> usize {
        let mut below = vec![repo_id];
        let mut count = 0;
        while let Some(id) = below.pop()
            && count < self.len()
        {
            for fork in self.ids_in_repo(id) {
                count += 1;
                below.push(fork);
            }
        }
        count.min(self.len().saturating_sub(1))
    }

    /// The fork of `repo_id` that becomes the network's new upstream when `repo_id` is a
    /// deleted root: the oldest public fork, else the oldest fork.
    #[must_use]
    pub fn heir(&self, repo_id: i64) -> Option<&Arc<Repo>> {
        self.forks(repo_id)
            .min_by_key(|r| (r.is_private(), r.created_at, r.id))
    }

    /// The root of the fork network of `repo_id`: the last ancestor its `fork_of` chain names,
    /// at any depth, or `repo_id` itself for a root.
    #[must_use]
    pub fn root(&self, repo_id: i64) -> i64 {
        let mut id = repo_id;
        for _ in 0..self.len() {
            match self.get(id).and_then(|r| r.fork_of) {
                Some(parent) => id = parent,
                None => break,
            }
        }
        id
    }
}

impl Entity for App {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    /// The owner, so that [`Rows::children`] lists the apps of an account.
    fn parent_id(&self) -> Option<i64> {
        Some(self.owner_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![
            format!("slug:{}", self.slug.to_ascii_lowercase()),
            format!("client:{}", self.client_id),
        ]
    }
}

impl Rows<App> {
    #[must_use]
    pub fn by_slug(&self, slug: &str) -> Option<&Arc<App>> {
        self.by_key(&format!("slug:{}", slug.to_ascii_lowercase()))
    }

    #[must_use]
    pub fn by_client_id(&self, client_id: &str) -> Option<&Arc<App>> {
        self.by_key(&format!("client:{client_id}"))
    }
}

impl Entity for Installation {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.app_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![format!("{}/{}", self.app_id, self.account_id)]
    }
}

impl Rows<Installation> {
    #[must_use]
    pub fn of(&self, app_id: i64, account_id: i64) -> Option<&Arc<Installation>> {
        self.by_key(&format!("{app_id}/{account_id}"))
    }
}

impl Entity for Token {
    fn id(&self) -> i64 {
        self.id
    }
    fn parent_id(&self) -> Option<i64> {
        self.installation_id.or(self.user_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![self.token.clone()]
    }
    fn keep_on_reset(&self) -> bool {
        self.owner_seeded && !self.revoked
    }
}

impl Rows<Token> {
    #[must_use]
    pub fn by_value(&self, token: &str) -> Option<&Arc<Token>> {
        self.by_key(token)
    }
}

impl Entity for Issue {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn alt_id(&self) -> Option<i64> {
        self.pull.as_ref().map(|p| p.id)
    }
    fn alt_node_id(&self) -> Option<&str> {
        self.pull.as_ref().map(|p| p.node_id.as_str())
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn number(&self) -> Option<i64> {
        Some(self.number)
    }
    fn parent_id(&self) -> Option<i64> {
        self.pull.as_ref()?.head.repo_id
    }
    /// For a pull request, the [`local_reference`] or [`named_reference`] key of each issue
    /// that a word after a closing keyword of its body may name: a superset of the issues that
    /// the body closes.
    fn references(&self) -> Vec<i64> {
        let Some(body) = self.body.as_deref().filter(|_| self.pull.is_some()) else {
            return Vec::new();
        };
        let mut local = Vec::new();
        let mut keys = Vec::new();
        let mut after_keyword = false;
        let mut read = |word: &[u8]| {
            if after_keyword {
                reference_keys(word, &mut local, &mut keys);
            }
            let mut keyword = word;
            while let [b'(', rest @ ..] = keyword {
                keyword = rest;
            }
            while let [rest @ .., b':'] = keyword {
                keyword = rest;
            }
            after_keyword = CLOSING_KEYWORDS
                .iter()
                .any(|k| k.as_bytes().eq_ignore_ascii_case(keyword));
        };
        for part in body
            .as_bytes()
            .split(|b| matches!(b, b' ' | b'\t'..=b'\r'))
            .filter(|part| !part.is_empty())
        {
            if part.is_ascii() {
                read(part);
            } else if let Ok(part) = std::str::from_utf8(part) {
                part.split_whitespace().for_each(|w| read(w.as_bytes()));
            }
        }
        local.sort_unstable();
        local.dedup();
        keys.extend(local.into_iter().map(|n| local_reference(self.repo_id, n)));
        keys.sort_unstable();
        keys.dedup();
        keys
    }
    fn same_references(&self, old: &Issue) -> bool {
        self.pull.is_some() == old.pull.is_some()
            && self.repo_id == old.repo_id
            && self.body == old.body
    }
}

/// The key under which [`Rows::referring`] finds a pull request of repository `repo_id` whose
/// body may close its issue `number` without naming a repository, as `#5` or `GH-5` do.
#[must_use]
pub fn local_reference(repo_id: i64, number: i64) -> i64 {
    let mut hasher = FixedState::default().build_hasher();
    hasher.write_u8(b'#');
    hasher.write_i64(repo_id);
    hasher.write_i64(number);
    hasher.finish().cast_signed()
}

/// The key under which [`Rows::referring`] finds a pull request whose body may close issue
/// `number` of the repository `owner/name`, in any case, as `owner/name#5` or an issue URL do.
#[must_use]
pub fn named_reference(owner: &str, name: &str, number: i64) -> i64 {
    named_key(owner.as_bytes(), name.as_bytes(), number)
}

fn named_key(owner: &[u8], name: &[u8], number: i64) -> i64 {
    let mut hasher = FixedState::default().build_hasher();
    for part in [owner, name] {
        hasher.write_u8(b'/');
        for byte in part {
            hasher.write_u8(byte.to_ascii_lowercase());
        }
    }
    hasher.write_i64(number);
    hasher.finish().cast_signed()
}

#[inline(never)]
fn reference_keys(word: &[u8], local: &mut Vec<i64>, keys: &mut Vec<i64>) {
    let mut word = word;
    while let [b'(', rest @ ..] = word {
        word = rest;
    }
    if let [b'#', rest @ ..] = word {
        local.extend(leading_number(rest));
        return;
    }
    if word
        .get(..3)
        .is_some_and(|gh| gh.eq_ignore_ascii_case(b"gh-"))
    {
        local.extend(leading_number(&word[3..]));
    }
    if let Some(at) = word.iter().position(|&b| b == b'#')
        && let Some((owner, name)) = split_once(&word[..at], b'/')
    {
        keys.extend(leading_number(&word[at + 1..]).map(|n| named_key(owner, name, n)));
    }
    let mut before: [&[u8]; 3] = [b"", b"", b""];
    for (at, segment) in word.split(|&b| b == b'/').enumerate() {
        let [owner, name, kind] = before;
        if at >= 3
            && matches!(kind, b"issues" | b"pull")
            && let Some(number) = leading_number(segment)
        {
            keys.push(named_key(owner, name, number));
        }
        before = [name, kind, segment];
    }
}

fn split_once(bytes: &[u8], at: u8) -> Option<(&[u8], &[u8])> {
    let i = bytes.iter().position(|&b| b == at)?;
    Some((&bytes[..i], &bytes[i + 1..]))
}

fn leading_number(text: &[u8]) -> Option<i64> {
    let run = &text[..text.iter().take_while(|b| b.is_ascii_digit()).count()];
    if run.is_empty() {
        return None;
    }
    run.iter().try_fold(0_i64, |n, d| {
        n.checked_mul(10)?.checked_add(i64::from(d - b'0'))
    })
}

impl Rows<Issue> {
    /// Pull requests whose head is in the repository, including pull requests against a fork.
    pub fn pulls_with_head_repo(&self, repo_id: i64) -> impl Iterator<Item = &Arc<Issue>> {
        self.children(repo_id)
    }

    /// Pull requests with a head or base on the branch. Each pull request occurs once.
    pub fn pulls_on_branch<'a>(
        &'a self,
        repo_id: i64,
        branch: &'a str,
    ) -> impl Iterator<Item = &'a Arc<Issue>> {
        let head_matches =
            move |p: &Pull| p.head.repo_id == Some(repo_id) && p.head.ref_name == branch;
        let heads = self
            .pulls_with_head_repo(repo_id)
            .filter(move |issue| issue.pull.as_ref().is_some_and(head_matches));
        let bases = self.in_repo(repo_id).filter(move |issue| {
            issue
                .pull
                .as_ref()
                .is_some_and(|p| p.base.ref_name == branch && !head_matches(p))
        });
        heads.chain(bases)
    }
}

macro_rules! entity {
    ($t:ty, parent: $parent:ident) => {
        impl Entity for $t {
            fn id(&self) -> i64 {
                self.id
            }
            fn node_id(&self) -> Option<&str> {
                Some(&self.node_id)
            }
            fn repo_id(&self) -> Option<i64> {
                Some(self.repo_id)
            }
            fn parent_id(&self) -> Option<i64> {
                Some(self.$parent)
            }
        }
    };
    ($t:ty) => {
        impl Entity for $t {
            fn id(&self) -> i64 {
                self.id
            }
            fn node_id(&self) -> Option<&str> {
                Some(&self.node_id)
            }
            fn repo_id(&self) -> Option<i64> {
                Some(self.repo_id)
            }
        }
    };
}

entity!(IssueComment, parent: issue_id);
entity!(Review, parent: issue_id);
entity!(ReviewComment, parent: issue_id);
entity!(ReviewThread, parent: issue_id);
entity!(Reaction, parent: subject_id);
entity!(CheckSuite);
entity!(CheckRun, parent: check_suite_id);
entity!(Status);
entity!(ReleaseAsset, parent: release_id);
entity!(WorkflowRun, parent: workflow_id);
entity!(WorkflowJob, parent: run_id);

impl Entity for Label {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![pair(self.repo_id, &self.name)]
    }
}

impl Entity for Environment {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![pair(self.repo_id, &self.name)]
    }
}

impl Rows<Environment> {
    /// Case-insensitive, as GitHub matches environment names.
    #[must_use]
    pub fn by_name(&self, repo_id: i64, name: &str) -> Option<&Arc<Environment>> {
        self.by_key(&pair(repo_id, name))
    }
}

impl Rows<Label> {
    /// Case-insensitive, as GitHub matches label names.
    #[must_use]
    pub fn by_name(&self, repo_id: i64, name: &str) -> Option<&Arc<Label>> {
        self.by_key(&pair(repo_id, name))
    }
}

impl Entity for Release {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn keys(&self) -> Vec<String> {
        vec![format!("{}/{}", self.repo_id, self.tag_name)]
    }
}

impl Rows<Release> {
    #[must_use]
    pub fn by_tag(&self, repo_id: i64, tag: &str) -> Option<&Arc<Release>> {
        self.by_key(&format!("{repo_id}/{tag}"))
    }
}

impl Entity for Ruleset {
    fn id(&self) -> i64 {
        self.id
    }
    fn node_id(&self) -> Option<&str> {
        Some(&self.node_id)
    }
    fn repo_id(&self) -> Option<i64> {
        self.repo_id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.source_id)
    }
}

impl Entity for Delivery {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        self.repo_id
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.hook_id)
    }
    fn keep_on_reset(&self) -> bool {
        true
    }
}

/// One entry of GitHub's events API: what an actor did in a repository, as the feeds list it.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityEvent {
    pub id: i64,
    /// GitHub's event type, such as `PushEvent`.
    pub kind: &'static str,
    pub actor_id: i64,
    pub repo_id: i64,
    /// The repository's `owner/name` when the event happened; a later rename keeps it.
    pub repo_name: String,
    /// The organization that owned the repository, if one did.
    pub org_id: Option<i64>,
    pub payload: serde_json::Value,
    /// Whether the repository was public when the event happened.
    pub public: bool,
    pub created_at: Timestamp,
    /// At least the newest `created_at` of this event and of every event with a lower ID, so a
    /// feed can stop at the first event below which every event has expired, also after the
    /// clock moved back.
    pub newest_so_far: Timestamp,
}

impl ActivityEvent {
    /// How long GitHub's feeds list an event after it happened.
    pub const RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;
}

/// A list of [`ActivityEvents`] that [`Rows::events_in`] reads from an index. A public list
/// holds the events whose repository was public when they happened; a feed still checks the
/// repository's visibility now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventList {
    /// Every event of a repository of the organization.
    Org(i64),
    Public,
    PublicOrg(i64),
    PublicActor(i64),
    PublicRepo(i64),
}

impl EventList {
    fn key(self) -> i64 {
        let (id, list) = match self {
            EventList::Org(id) => (id, 0),
            EventList::Public => (0, 1),
            EventList::PublicOrg(id) => (id, 2),
            EventList::PublicActor(id) => (id, 3),
            EventList::PublicRepo(id) => (id, 4),
        };
        id.wrapping_mul(8).wrapping_add(list)
    }

    fn holds(self, event: &ActivityEvent) -> bool {
        match self {
            EventList::Org(id) => event.org_id == Some(id),
            EventList::Public => event.public,
            EventList::PublicOrg(id) => event.public && event.org_id == Some(id),
            EventList::PublicActor(id) => event.public && event.actor_id == id,
            EventList::PublicRepo(id) => event.public && event.repo_id == id,
        }
    }
}

impl Entity for ActivityEvent {
    fn id(&self) -> i64 {
        self.id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn parent_id(&self) -> Option<i64> {
        Some(self.actor_id)
    }
    /// The [`EventList`]s of the event, so that [`Rows::events_in`] lists them.
    fn references(&self) -> Vec<i64> {
        let mut lists: Vec<EventList> = self.org_id.map(EventList::Org).into_iter().collect();
        if self.public {
            lists.extend([
                EventList::Public,
                EventList::PublicActor(self.actor_id),
                EventList::PublicRepo(self.repo_id),
            ]);
            lists.extend(self.org_id.map(EventList::PublicOrg));
        }
        lists.into_iter().map(EventList::key).collect()
    }
}

impl Rows<ActivityEvent> {
    /// The events of `list`, in ID order, from an index.
    pub fn events_in(
        &self,
        list: EventList,
    ) -> impl DoubleEndedIterator<Item = &Arc<ActivityEvent>> {
        self.referring(list.key())
            .filter(move |event| list.holds(event))
    }
}
