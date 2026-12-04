use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use foldhash::fast::FixedState;
use hubdouble_api_orgs::TeamViewer;
use hubdouble_auth::{Actor, Target, authorize};
use hubdouble_git::{Ancestry, Git, ObjectId};
use hubdouble_gql::{Args, Conn, Ctx, ErrorType, GqlError, Obj, Resolved, connection};
use hubdouble_model::{
    Account, AccountKind, Grant, Issue, IssueState, Pull, ReactionContent, ReactionSubjectKind,
    Repo, Requirement, ReviewState, Scope, StateReason, Visibility,
};
use hubdouble_store::{
    Accounts, IssueComments, Issues, Labels, Reactions, Repos, ReviewComments, Reviews, Teams, Tx,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::kstem::kstem;
use crate::plain::plain_text;
use crate::query::{
    Clause, Count, Filter, Is, Missing, Node, Person, Query, Review, Scope as QueryScope, SortKey,
    Status, When, Word,
};

const fn read(grants: &'static [Grant]) -> Requirement {
    Requirement {
        any_of: grants,
        all_of: &[],
        scope: Scope::Repo,
        scopes: &[],
    }
}

const PULLS: Requirement = read(&[Grant::read("pull_requests")]);
const ISSUES: Requirement = read(&[Grant::read("issues")]);
const PULL_COMMITS: usize = 250;
pub(crate) const PHRASE_SLOP: usize = 10;
pub(crate) const TEXT_CHARS: usize = 256;
pub(crate) const TOO_LONG: &str = "The search is longer than 256 characters.";

pub(crate) fn search(cx: &Ctx<'_>, _: &Obj, args: &Args) -> Result<Resolved, GqlError> {
    let kind = args.get::<String>("type")?.unwrap_or_default();
    if !matches!(kind.as_str(), "ISSUE" | "ISSUE_ADVANCED" | "ISSUE_HYBRID") {
        return Err(GqlError::new(
            ErrorType::NotImplemented,
            format!("search(type: {kind}) is not implemented"),
        ));
    }
    let text = args.get::<String>("query")?.unwrap_or_default();
    let q = Query::parse(&text);
    if q.text_chars > TEXT_CHARS {
        return Err(GqlError::new(ErrorType::Unprocessable, TOO_LONG));
    }
    let found = run(cx.tx, cx.git, cx.actor, &q, usize::MAX);
    connection(
        "SearchResultItemConnection",
        &found,
        args,
        |i| i.id.to_string(),
        |i| Resolved::Object {
            type_name: if i.pull.is_some() {
                "PullRequest"
            } else {
                "Issue"
            },
            value: Arc::<Issue>::clone(i),
        },
    )
}

pub(crate) fn nodes(_: &Ctx<'_>, obj: &Obj, _: &Args) -> Result<Resolved, GqlError> {
    let conn = obj.get::<Conn>()?;
    Ok(Resolved::List(
        conn.edges.iter().map(|e| e.node.clone()).collect(),
    ))
}

pub(crate) fn issue_count(_: &Ctx<'_>, obj: &Obj, _: &Args) -> Result<Resolved, GqlError> {
    Ok(Resolved::Leaf(obj.get::<Conn>()?.total_count.into()))
}

struct Env<'a> {
    tx: &'a Tx,
    git: &'a Git,
    actor: &'a Actor,
    phrases: Phrases,
    numbers: Vec<i64>,
    shas: Vec<&'a str>,
    histories: RefCell<Histories>,
    closed_by_pull: RefCell<HashMap<i64, Vec<i64>>>,
    teams_of: RefCell<HashMap<i64, Vec<i64>>>,
}

type Histories = HashMap<(i64, ObjectId), Ancestry>;

impl Env<'_> {
    fn closes(&self, pull: &Issue, issue_id: i64) -> bool {
        self.closed_by_pull
            .borrow_mut()
            .entry(pull.id)
            .or_insert_with(|| {
                hubdouble_api_issues::closing_issues(self.tx, pull)
                    .map(|closed| closed.id)
                    .collect()
            })
            .contains(&issue_id)
    }

    fn on_requested_team(&self, p: &Pull, user: i64) -> bool {
        if p.requested_teams.is_empty() {
            return false;
        }
        let mut teams_of = self.teams_of.borrow_mut();
        let teams = teams_of.entry(user).or_insert_with(|| {
            let mut ids: Vec<i64> = self
                .tx
                .table::<Teams>()
                .teams_of(user)
                .map(|t| t.id)
                .collect();
            ids.sort_unstable();
            ids
        });
        p.requested_teams
            .iter()
            .any(|t| teams.binary_search(t).is_ok())
    }
}

fn readable(env: &Env<'_>, issue: &Issue, requirement: &Requirement) -> bool {
    env.tx
        .table::<Repos>()
        .get(issue.repo_id)
        .is_some_and(|repo| authorize(env.tx, env.actor, requirement, Target::Repo(repo)).is_ok())
}

pub(crate) struct Targets {
    pub(crate) listed: bool,
    pub(crate) visible: bool,
    pub(crate) readable: bool,
}

pub(crate) fn targets(tx: &Tx, actor: &Actor, q: &Query<'_>) -> Targets {
    let mut repos: Vec<&str> = q.repos.clone();
    let mut owners: Vec<&str> = q.owners.clone();
    for (negated, f) in q.filters() {
        match *f {
            Filter::Repo(name) if !negated => repos.push(name),
            Filter::Owner(login) if !negated => owners.push(login),
            _ => {}
        }
    }
    let searchable = |repo: &Arc<Repo>| searchable(tx, actor, repo);
    let named = repos
        .iter()
        .filter_map(|full| named_repo(tx, full))
        .any(&searchable);
    let mut accounts: Vec<&Arc<Account>> = owners
        .iter()
        .filter_map(|login| lookup(tx, actor, login))
        .collect();
    accounts.sort_unstable_by_key(|a| a.id);
    accounts.dedup_by_key(|a| a.id);
    let owned = accounts
        .iter()
        .any(|a| tx.table::<Repos>().children(a.id).any(&searchable));
    Targets {
        listed: !(repos.is_empty() && owners.is_empty()),
        visible: named || !accounts.is_empty(),
        readable: named || owned,
    }
}

/// Whether each person qualifier key, such as `author:` or `assignee:`, names at least one
/// account that exists, with `@me` the signed-in account and `assignee:*` any assignee.
pub(crate) fn people_known(tx: &Tx, actor: &Actor, q: &Query<'_>) -> bool {
    let mut keys: Vec<(Person, bool)> = Vec::new();
    for (_, f) in q.filters() {
        if let Filter::Person(role, login) = *f {
            let known =
                (role, login) == (Person::Assignee, "*") || lookup(tx, actor, login).is_some();
            match keys.iter_mut().find(|(seen, _)| *seen == role) {
                Some((_, any)) => *any |= known,
                None => keys.push((role, known)),
            }
        }
    }
    keys.iter().all(|(_, known)| *known)
}

fn searchable(tx: &Tx, actor: &Actor, repo: &Arc<Repo>) -> bool {
    authorize(tx, actor, &PULLS, Target::Repo(repo)).is_ok()
        || authorize(tx, actor, &ISSUES, Target::Repo(repo)).is_ok()
}

/// Whether the query names a repository or an account, and each one that it names is an
/// organization or a repository that the actor can search in one, the only scope in which
/// GitHub knows issue statuses.
pub(crate) fn organization_scope(tx: &Tx, actor: &Actor, q: &Query<'_>) -> bool {
    let organization = |a: &Account| a.kind == AccountKind::Organization;
    let in_organization = |full: &&str| {
        named_repo(tx, full)
            .filter(|repo| searchable(tx, actor, repo))
            .and_then(|repo| tx.table::<Accounts>().get(repo.owner_id))
            .is_some_and(|a| organization(a))
    };
    !(q.repos.is_empty() && q.owners.is_empty())
        && q.repos.iter().all(in_organization)
        && q.owners
            .iter()
            .all(|login| lookup(tx, actor, login).is_some_and(|a| organization(a)))
}

/// The issues and pull requests that the query finds, read from at most `repo_limit` of the
/// repositories in its scope that the actor can search, in the order of their IDs.
pub(crate) fn run<'t>(
    tx: &'t Tx,
    git: &Git,
    actor: &Actor,
    q: &Query<'_>,
    repo_limit: usize,
) -> Vec<&'t Arc<Issue>> {
    if q.finds_nothing() {
        return Vec::new();
    }
    let env = Env {
        tx,
        git,
        actor,
        phrases: Phrases::new(q.every_term()),
        numbers: query_numbers(q),
        shas: query_shas(q),
        histories: RefCell::default(),
        closed_by_pull: RefCell::default(),
        teams_of: RefCell::default(),
    };
    let repos = repos(tx, actor, q);
    let mut found = Vec::new();
    let in_scope = |repo: &&Arc<Repo>| q.clauses.iter().all(|c| holds_for_repo(&env, c, repo));
    let searchable = repos.into_iter().filter(in_scope).filter_map(|repo| {
        let pulls = authorize(tx, actor, &PULLS, Target::Repo(repo)).is_ok();
        let issues = authorize(tx, actor, &ISSUES, Target::Repo(repo)).is_ok();
        (pulls || issues).then_some((repo, pulls, issues))
    });
    for (repo, pulls, issues) in searchable.take(repo_limit) {
        found.extend(
            tx.table::<Issues>()
                .in_repo(repo.id)
                .filter(|i| if i.pull.is_some() { pulls } else { issues })
                .filter_map(|i| Some((i, matches(&env, q, repo, i)?))),
        );
    }
    let terms = q.wanted_terms();
    match q.sort {
        SortKey::BestMatch
            if !terms.is_empty() || !env.shas.is_empty() || !env.numbers.is_empty() =>
        {
            let terms = Phrases::new(terms);
            found.sort_by_cached_key(|&(i, hit)| {
                (hit, title_matches(i, &terms), i.created_at, i.id)
            });
        }
        _ if !q.then.is_empty() => {
            found.sort_unstable_by_key(|(i, _)| (i.created_at, i.id));
            for &key in q.then.iter().rev().chain([&(q.sort, q.ascending)]) {
                found.sort_by_cached_key(|(i, _)| sort_value(tx, i, key, q.ascending));
            }
        }
        SortKey::BestMatch | SortKey::Created => {
            found.sort_unstable_by_key(|(i, _)| (i.created_at, i.id));
        }
        SortKey::Updated => found.sort_unstable_by_key(|(i, _)| (i.updated_at, i.id)),
        key => found.sort_by_cached_key(|(i, _)| {
            (
                sort_value(tx, i, (key, q.ascending), q.ascending),
                i.created_at,
                i.id,
            )
        }),
    }
    if !q.ascending {
        found.reverse();
    }
    found.into_iter().map(|(i, _)| i).collect()
}

fn sort_value(tx: &Tx, i: &Issue, (key, ascending): (SortKey, bool), first: bool) -> (bool, i64) {
    let (none_last, value) = match key {
        SortKey::BestMatch | SortKey::Created => (false, i.created_at.0),
        SortKey::Updated => (false, i.updated_at.0),
        SortKey::Comments => (false, comments(tx, i)),
        SortKey::Reactions(content) => {
            let count = reactions(tx, i, content);
            (ascending && content.is_some() && count == 0, count)
        }
        SortKey::Interactions => (false, comments(tx, i) + reactions(tx, i, None)),
    };
    (
        none_last == first,
        if ascending == first { value } else { !value },
    )
}

fn query_numbers(q: &Query<'_>) -> Vec<i64> {
    if !q.scope.ids {
        return Vec::new();
    }
    q.numbers.clone()
}

fn query_shas<'q>(q: &'q Query<'_>) -> Vec<&'q str> {
    if !q.scope.ids {
        return Vec::new();
    }
    let mut shas: Vec<&str> = q
        .every_term()
        .into_iter()
        .chain(&q.optional)
        .flat_map(|term| term.text.split(|c: char| !c.is_alphanumeric() && c != '_'))
        .filter(|word| is_sha(word))
        .collect();
    shas.sort_unstable();
    shas.dedup();
    shas
}

fn repos<'t>(tx: &'t Tx, actor: &Actor, q: &Query<'_>) -> impl Iterator<Item = &'t Arc<Repo>> {
    let table = tx.table::<Repos>();
    let sorted = |mut ids: Vec<i64>| {
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    let ids = |logins: &[&str]| {
        sorted(
            logins
                .iter()
                .filter_map(|login| lookup(tx, actor, login).map(|a| a.id))
                .collect(),
        )
    };
    let dropped_owners = ids(&q.dropped_owners);
    let kept_owner = |id: &i64| dropped_owners.binary_search(id).is_err();
    let owners: Vec<i64> = ids(&q.owners).into_iter().filter(kept_owner).collect();
    let dropped = sorted(
        q.dropped_repos
            .iter()
            .filter_map(|full| named_repo(tx, full).map(|r| r.id))
            .collect(),
    );
    let named: Vec<&Arc<Repo>> = q
        .repos
        .iter()
        .filter_map(|full| named_repo(tx, full))
        .filter(|r| dropped.binary_search(&r.id).is_err() && kept_owner(&r.owner_id))
        .collect();
    let listed = !q.repos.is_empty() || !q.owners.is_empty();
    let dropped_any = !q.dropped_repos.is_empty() || !q.dropped_owners.is_empty();
    let widened = named.is_empty() && owners.is_empty() && dropped_any;
    let (every, mut chosen) = if !listed || widened {
        (Some(table.iter()), Vec::new())
    } else {
        let chosen: Vec<&Arc<Repo>> = named
            .into_iter()
            .chain(owners.iter().flat_map(|id| table.children(*id)))
            .collect();
        (None, chosen)
    };
    chosen.sort_unstable_by_key(|r| r.id);
    chosen.dedup_by_key(|r| r.id);
    every.into_iter().flatten().chain(chosen)
}

fn named_repo<'t>(tx: &'t Tx, full: &str) -> Option<&'t Arc<Repo>> {
    let (owner, name) = full.split_once('/')?;
    let owner = tx
        .table::<Accounts>()
        .by_login(owner.trim_end_matches(' '))?;
    tx.table::<Repos>()
        .by_name(owner.id, name.trim_end_matches(' '))
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hit {
    Text,
    Id,
}

fn matches(env: &Env<'_>, q: &Query<'_>, repo: &Repo, i: &Issue) -> Option<Hit> {
    if !q.clauses.iter().all(|c| holds(env, c, repo, i)) {
        return None;
    }
    let mut text = Text {
        tx: env.tx,
        git: env.git,
        scope: q.scope,
        issue: i,
        phrases: &env.phrases,
        histories: &env.histories,
        unread: None,
        commits: None,
        found: Default::default(),
        places: Vec::new(),
    };
    if env.numbers.binary_search(&i.number).is_ok() || text.in_commits(&env.shas) {
        return Some(Hit::Id);
    }
    (q.terms.iter().all(|t| text.has(t))
        && !q.excluded.iter().any(|t| text.has(t))
        && q.groups
            .iter()
            .all(|g| evaluate(env, g, repo, i, &mut text)))
    .then_some(Hit::Text)
}

fn holds(env: &Env<'_>, clause: &Clause<'_>, repo: &Repo, i: &Issue) -> bool {
    clause
        .any
        .iter()
        .any(|f| filter(env, f, repo, Some(i)) == Some(true))
        != clause.negated
}

fn holds_for_repo(env: &Env<'_>, clause: &Clause<'_>, repo: &Repo) -> bool {
    clause
        .any
        .iter()
        .try_fold(false, |any, f| Some(any | filter(env, f, repo, None)?))
        .is_none_or(|any| any != clause.negated)
}

fn evaluate(env: &Env<'_>, node: &Node<'_>, repo: &Repo, i: &Issue, text: &mut Text<'_>) -> bool {
    match node {
        Node::Term { negated, term } => text.has(term) != *negated,
        Node::Filter { negated, filter: f } => {
            (filter(env, f, repo, Some(i)) == Some(true)) != *negated
        }
        Node::Any(nodes) => nodes.iter().any(|n| evaluate(env, n, repo, i, text)),
        Node::OneField(words) => text.in_one_field(words),
    }
}

fn filter(env: &Env<'_>, f: &Filter<'_>, repo: &Repo, issue: Option<&Issue>) -> Option<bool> {
    let tx = env.tx;
    let pull = issue.and_then(|i| i.pull.as_ref());
    Some(match (f, issue) {
        (Filter::Repo(full), _) => named_repo(tx, full).is_some_and(|r| r.id == repo.id),
        (Filter::Owner(login), _) => account(env, login).is_some_and(|a| a.id == repo.owner_id),
        (Filter::Is(is), _) => return is_state(*is, repo, issue),
        (Filter::Language(name), _) => repo
            .language
            .as_deref()
            .is_some_and(|l| l.eq_ignore_ascii_case(name)),
        (Filter::Archived(archived), _) => repo.archived == *archived,
        (_, None) => return None,
        (Filter::Head(h), _) => pull.is_some_and(|p| starts_with_ignore_case(&p.head.ref_name, h)),
        (Filter::Base(b), _) => pull.is_some_and(|p| starts_with_ignore_case(&p.base.ref_name, b)),
        (Filter::Person(person, login), Some(i)) => involves(env, *person, login, i),
        (Filter::Team(name), Some(i)) => {
            team_id(env, name).is_some() && {
                let handle = format!("@{name}");
                texts(tx, i).any(|t| mentions(t, &handle))
            }
        }
        (Filter::TeamReviewRequested(name), _) => pull
            .zip(team_id(env, name))
            .is_some_and(|(p, id)| p.requested_teams.contains(&id)),
        (Filter::Label(group), Some(i)) => {
            let labels = tx.table::<Labels>();
            i.label_ids
                .iter()
                .filter_map(|id| labels.get(*id))
                .any(|label| {
                    group
                        .iter()
                        .any(|name| label.name.eq_ignore_ascii_case(name))
                })
        }
        (Filter::Milestone | Filter::Project, _) => false,
        (Filter::Status(status), Some(i)) => pull.is_some_and(|p| {
            use hubdouble_api_checks::RollupState as R;
            let state = hubdouble_api_checks::rollup_state(tx, i.repo_id, &p.head.sha);
            matches!(
                (status, state.unwrap_or(R::Pending)),
                (Status::Success, R::Success)
                    | (Status::Pending, R::Pending)
                    | (Status::Failure, R::Failure | R::Error)
            )
        }),
        (Filter::Count(kind, bounds), Some(i)) => bounds.admits(match kind {
            Count::Comments => comments(tx, i),
            Count::Reactions => reactions(tx, i, None),
            Count::Interactions => comments(tx, i) + reactions(tx, i, None),
        }),
        (Filter::Date(when, bounds), Some(i)) => match when {
            When::Created => Some(i.created_at),
            When::Updated => Some(i.updated_at),
            When::Closed => i.closed_at,
            When::Merged => pull.and_then(|p| p.merged_at),
        }
        .is_some_and(|t| bounds.admits(t)),
        (Filter::Draft(draft), _) => pull.is_some_and(|p| p.draft == *draft),
        (Filter::Review(review), Some(i)) => pull.is_some_and(|p| reviewed(tx, *review, i, p)),
        (Filter::Missing(missing), Some(i)) => match missing {
            Missing::Label => i.label_ids.is_empty(),
            Missing::Assignee => i.assignee_ids.is_empty(),
            Missing::Milestone | Missing::Project => true,
        },
        (Filter::LinkedPull, Some(i)) => {
            pull.is_none()
                && hubdouble_api_issues::closing_pull_candidates(tx, i)
                    .any(|p| env.closes(p, i.id) && readable(env, p, &PULLS))
        }
        (Filter::LinkedIssue, Some(i)) => {
            pull.is_some()
                && hubdouble_api_issues::closing_issues(tx, i).any(|c| readable(env, c, &ISSUES))
        }
        (Filter::Reason(StateReason::Completed), Some(i)) => {
            i.state == IssueState::Closed
                && !matches!(
                    i.state_reason,
                    Some(StateReason::NotPlanned | StateReason::Duplicate)
                )
        }
        (Filter::Reason(StateReason::Reopened), Some(i)) => {
            i.state_reason == Some(StateReason::Reopened)
        }
        (Filter::Reason(reason), Some(i)) => {
            i.state == IssueState::Closed && i.state_reason == Some(*reason)
        }
        (Filter::InProgress, Some(i)) => pull.is_some() && i.state == IssueState::Open,
    })
}

fn is_state(is: Is, repo: &Repo, issue: Option<&Issue>) -> Option<bool> {
    let pull = issue.and_then(|i| i.pull.as_ref());
    Some(match (is, issue) {
        (Is::Public, _) => repo.visibility == Visibility::Public,
        (Is::Private, _) => repo.visibility != Visibility::Public,
        (Is::Archived, _) => repo.archived,
        (_, None) => return None,
        (Is::Pull, _) => pull.is_some(),
        (Is::Issue, _) => pull.is_none(),
        (Is::Open, Some(i)) => i.state == IssueState::Open,
        (Is::Closed, Some(i)) => i.state == IssueState::Closed,
        (Is::Merged, _) => pull.is_some_and(|p| p.merged_at.is_some()),
        (Is::Unmerged, _) => pull.is_some_and(|p| p.merged_at.is_none()),
        (Is::Draft, _) => pull.is_some_and(|p| p.draft),
        (Is::Locked, Some(i)) => i.locked,
        (Is::Unlocked, Some(i)) => !i.locked,
        (Is::Queued, _) => false,
    })
}

fn account<'t>(env: &Env<'t>, login: &str) -> Option<&'t Arc<Account>> {
    lookup(env.tx, env.actor, login)
}

fn lookup<'t>(tx: &'t Tx, actor: &Actor, login: &str) -> Option<&'t Arc<Account>> {
    if login.eq_ignore_ascii_case("@me") {
        let me = actor.account()?;
        return tx.table::<Accounts>().get(me.id);
    }
    let accounts = tx.table::<Accounts>();
    match login.strip_prefix("app/") {
        Some(slug) => accounts.by_login(&format!("{slug}[bot]")),
        None => accounts.by_login(login),
    }
}

fn team_id(env: &Env<'_>, name: &str) -> Option<i64> {
    let (org, slug) = name.split_once('/')?;
    let org = env.tx.table::<Accounts>().by_login(org)?;
    env.tx
        .table::<Teams>()
        .by_slug(org.id, slug)
        .filter(|t| TeamViewer::authorized(env.tx, env.actor, org).can_see(t))
        .map(|t| t.id)
}

fn has_reviewed(tx: &Tx, i: &Issue, user: i64) -> bool {
    tx.table::<Reviews>()
        .children(i.id)
        .any(|r| r.user_id == user && r.state != ReviewState::Pending)
}

fn involves(env: &Env<'_>, person: Person, login: &str, i: &Issue) -> bool {
    let tx = env.tx;
    if person == Person::Assignee && login == "*" {
        return !i.assignee_ids.is_empty();
    }
    let Some(who) = account(env, login) else {
        return false;
    };
    let pull = i.pull.as_ref();
    let commented = || {
        tx.table::<IssueComments>()
            .children(i.id)
            .any(|c| c.user_id == who.id)
    };
    let mentioned = || {
        let handle = format!("@{}", who.login);
        texts(tx, i).any(|t| mentions(t, &handle))
    };
    let requested = |p: &Pull| p.requested_reviewers.contains(&who.id);
    match person {
        Person::Author => i.user_id == who.id,
        Person::Assignee => i.assignee_ids.contains(&who.id),
        Person::Mentions => mentioned(),
        Person::Commenter => commented(),
        Person::Involves => {
            i.user_id == who.id || i.assignee_ids.contains(&who.id) || commented() || mentioned()
        }
        Person::ReviewedBy => pull.is_some() && has_reviewed(tx, i, who.id),
        Person::ReviewRequested => {
            pull.is_some_and(|p| requested(p) || env.on_requested_team(p, who.id))
        }
        Person::UserReviewRequested => pull.is_some_and(requested),
        Person::TeamReviewRequestedUser => pull.is_some_and(|p| env.on_requested_team(p, who.id)),
        Person::ReviewInvolves => pull.is_some_and(|p| {
            requested(p) || env.on_requested_team(p, who.id) || has_reviewed(tx, i, who.id)
        }),
    }
}

fn reviewed(tx: &Tx, review: Review, i: &Issue, p: &Pull) -> bool {
    let state = || hubdouble_api_pulls::review_state(tx, i, p);
    match review {
        Review::None => !hubdouble_api_pulls::has_counted_review(tx, i, p),
        Review::Required => state() == Some("REVIEW_REQUIRED"),
        Review::Approved => state() == Some("APPROVED"),
        Review::ChangesRequested => state() == Some("CHANGES_REQUESTED"),
    }
}

fn comments(tx: &Tx, i: &Issue) -> i64 {
    let n = tx.table::<IssueComments>().children(i.id).count()
        + review_comments(tx, i).count()
        + tx.table::<Reviews>()
            .children(i.id)
            .filter(|r| r.state != ReviewState::Pending && !r.body.is_empty())
            .count();
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) fn review_comments<'t>(
    tx: &'t Tx,
    i: &Issue,
) -> impl Iterator<Item = (i64, &'t str)> + 't {
    let reviews = tx.table::<Reviews>();
    tx.table::<ReviewComments>()
        .children(i.id)
        .filter(move |c| {
            c.review_id
                .and_then(|id| reviews.get(id))
                .is_none_or(|r| r.state != ReviewState::Pending)
        })
        .map(|c| (c.id, c.body.as_str()))
}

pub(crate) fn review_bodies<'t>(tx: &'t Tx, i: &Issue) -> impl Iterator<Item = &'t str> + 't {
    tx.table::<Reviews>()
        .children(i.id)
        .filter(|r| r.state != ReviewState::Pending && !r.body.is_empty())
        .map(|r| r.body.as_str())
}

fn reactions(tx: &Tx, i: &Issue, content: Option<ReactionContent>) -> i64 {
    let n = tx
        .table::<Reactions>()
        .children(i.id)
        .filter(|r| {
            r.subject_kind == ReactionSubjectKind::Issue && content.is_none_or(|c| r.content == c)
        })
        .count();
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn texts<'t>(tx: &'t Tx, i: &'t Issue) -> impl Iterator<Item = &'t str> {
    std::iter::once(i.title.as_str())
        .chain(i.body.as_deref())
        .chain(
            tx.table::<IssueComments>()
                .children(i.id)
                .map(|c| c.body.as_str()),
        )
}

fn login_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

fn mentions(text: &str, handle: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let handle = handle.to_ascii_lowercase();
    lower.match_indices(&handle).any(|(at, _)| {
        let before = lower[..at].chars().next_back();
        let mut after = lower[at + handle.len()..].chars();
        let ends = match after.next() {
            None => true,
            Some('.') => !after
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_'),
            Some(c) => !login_char(c) && c != '/',
        };
        !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') && ends
    })
}

/// The tokens of a word of the search text: its Unicode words, each whole and [`folded`].
pub(crate) fn words(text: &str) -> Vec<String> {
    text.unicode_words().map(folded).collect()
}

/// The form in which search compares a token: in lower case, with `‘` and `’` read as `'`.
pub(crate) fn folded(written: &str) -> String {
    let mut out = String::new();
    fold_into(&mut out, written);
    out
}

fn fold_into(out: &mut String, written: &str) {
    let straight = |c| match c {
        '\u{2018}' | '\u{2019}' => '\'',
        c => c,
    };
    out.clear();
    if written.is_ascii() {
        out.push_str(written);
        out.make_ascii_lowercase();
    } else if written.contains('Σ') {
        out.extend(written.to_lowercase().chars().map(straight));
    } else {
        out.extend(written.chars().flat_map(char::to_lowercase).map(straight));
    }
}

/// A token of a field, with its byte offsets, its lower case and `KStem` forms and its
/// position.
pub(crate) struct Token<W = String> {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) word: W,
    pub(crate) stemmed: W,
    pub(crate) at: usize,
    pub(crate) whole: bool,
}

fn each_token(text: &str, mut each: impl FnMut(Token<&str>)) {
    let mut lower = String::new();
    let mut emit = |(start, end): (usize, usize), at: usize, whole: bool| {
        fold_into(&mut lower, &text[start..end]);
        let stemmed = kstem(&lower);
        each(Token {
            start,
            end,
            word: &lower,
            stemmed: &stemmed,
            at,
            whole,
        });
    };
    let mut at = 0;
    each_word(text, |start, word| {
        if word.bytes().all(|b| b.is_ascii_alphanumeric()) {
            emit((start, start + word.len()), at, false);
            at += 1;
            return;
        }
        if !word.chars().all(char::is_alphanumeric) {
            emit((start, start + word.len()), at, true);
        }
        for (from, to) in runs(word) {
            emit((start + from, start + to), at, false);
            at += 1;
        }
    });
}

/// Calls `each` with the byte offset and the text of each Unicode word of `text` that holds
/// a letter or a digit, in order, as `unicode_word_indices` gives them.
pub(crate) fn each_word<'t>(text: &'t str, mut each: impl FnMut(usize, &'t str)) {
    if text.is_ascii() {
        ascii_words(text).for_each(|(start, word)| each(start, word));
    } else {
        text.unicode_word_indices()
            .for_each(|(start, word)| each(start, word));
    }
}

fn ascii_words(text: &str) -> impl Iterator<Item = (usize, &str)> + '_ {
    let bytes = text.as_bytes();
    let part = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let joins = |before: u8, mid: u8, after: u8| {
        (before.is_ascii_alphabetic()
            && after.is_ascii_alphabetic()
            && matches!(mid, b':' | b'.' | b'\''))
            || (before.is_ascii_digit()
                && after.is_ascii_digit()
                && matches!(mid, b',' | b';' | b'.' | b'\''))
    };
    let mut at = 0;
    std::iter::from_fn(move || {
        loop {
            let start = at + bytes.get(at..)?.iter().position(part)?;
            let mut end = start;
            loop {
                end += bytes[end..].iter().take_while(|b| part(b)).count();
                match bytes.get(end - 1..end + 2) {
                    Some(&[before, mid, after]) if joins(before, mid, after) => end += 2,
                    _ => break,
                }
            }
            at = end;
            let word = &text[start..end];
            if word.bytes().any(|b| b.is_ascii_alphanumeric()) {
                return Some((start, word));
            }
        }
    })
}

/// The tokens of a field in order. Each run of letters and digits of a Unicode word is a
/// token with its own position. A Unicode word that holds more than letters and digits, such
/// as `GH_TOKEN` or `can't`, is also a whole token at the position of its first run.
pub(crate) fn analyzed(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    each_token(text, |token| {
        out.push(Token {
            start: token.start,
            end: token.end,
            word: token.word.to_owned(),
            stemmed: token.stemmed.to_owned(),
            at: token.at,
            whole: token.whole,
        });
    });
    out
}

fn runs(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut start = None;
    text.char_indices()
        .map(Some)
        .chain([None])
        .filter_map(move |next| match (next, start) {
            (Some((i, c)), None) if c.is_alphanumeric() => {
                start = Some(i);
                None
            }
            (Some((_, c)), Some(_)) if c.is_alphanumeric() => None,
            (Some((i, _)), Some(s)) => {
                start = None;
                Some((s, i))
            }
            (None, Some(s)) => Some((s, text.len())),
            _ => None,
        })
}

fn title_matches(i: &Issue, terms: &Phrases) -> bool {
    let mut found = vec![false; terms.list.len()];
    terms.find_in(&i.title, &mut found, &mut Vec::new());
    found.contains(&true)
}

/// One word of a query. Its distinct tokens are its groups, and `words` holds for each group
/// the index of its token among the distinct tokens of all words of the query. The tokens of
/// a quoted word are a phrase, and those of a word without quotes stand in any order.
struct Phrase {
    len: usize,
    words: Vec<usize>,
    runs: Vec<Vec<(usize, usize)>>,
    slots: Vec<usize>,
    any_order: bool,
}

impl Phrase {
    fn new(word: &Word, distinct: &mut HashMap<String, usize, FixedState>) -> Phrase {
        let words = words(&word.text);
        let len = words.len();
        let mut group: HashMap<usize, usize> = HashMap::new();
        let mut ids: Vec<usize> = Vec::new();
        let mut runs: Vec<Vec<(usize, usize)>> = Vec::new();
        let mut slots: Vec<usize> = Vec::new();
        for (i, word) in words.into_iter().enumerate() {
            let next = distinct.len();
            let w = *distinct.entry(word).or_insert(next);
            let g = *group.entry(w).or_insert_with(|| {
                ids.push(w);
                runs.push(Vec::new());
                slots.push(0);
                runs.len() - 1
            });
            slots[g] += 1;
            match runs[g].last_mut() {
                Some((first, len)) if *first + *len == i => *len += 1,
                _ => runs[g].push((i, 1)),
            }
        }
        Phrase {
            len,
            words: ids,
            runs,
            slots,
            any_order: !word.quoted,
        }
    }

    /// Whether each phrase word can take its own position `p`, with `p + len - slot` from
    /// `start` to `start + 10`. The slots of one word take its positions in order, so the
    /// earliest free position that fits each slot decides. `cursors` holds, for each run of
    /// slots, the first position at or past the lowest place that the run can take. A call
    /// moves them forward, so `start` must not go down between calls.
    fn fits(
        &self,
        at: &[Vec<usize>],
        order: &[usize],
        start: usize,
        cursors: &mut [Vec<usize>],
    ) -> bool {
        order.iter().all(|&g| {
            let at = &at[self.words[g]];
            let mut free = 0;
            self.runs[g]
                .iter()
                .zip(&mut cursors[g])
                .all(|(&(first, run), cursor)| {
                    let low = (start + first).saturating_sub(self.len);
                    while at.get(*cursor).is_some_and(|&p| p < low) {
                        *cursor += 1;
                    }
                    let from = (*cursor).max(free);
                    let Some(&last) = at.get(from + run - 1) else {
                        return false;
                    };
                    free = from + run;
                    last + self.len < start + first + run + PHRASE_SLOP
                })
        })
    }

    /// Whether a Lucene phrase query with GitHub's slop of 10 finds the phrase at the
    /// positions `at`, which hold for each distinct query word the positions whose word or
    /// `KStem` form is that word. A repeated phrase word takes a new position each time, and
    /// the positions less their place in the phrase are at most 10 apart, in any order.
    fn placed(&self, at: &[Vec<usize>]) -> bool {
        if self.any_order {
            return !self.words.is_empty() && self.words.iter().all(|&w| !at[w].is_empty());
        }
        if self
            .words
            .iter()
            .zip(&self.slots)
            .any(|(&w, &n)| at[w].len() < n)
        {
            return false;
        }
        let mut order: Vec<usize> = (0..self.words.len()).collect();
        order.sort_by_key(|&g| at[self.words[g]].len());
        let Some(&rarest) = order.first() else {
            return false;
        };
        let first = self.runs[rarest][0].0;
        let mut cursors: Vec<Vec<usize>> = self.runs.iter().map(|r| vec![0; r.len()]).collect();
        let mut next = 0;
        for &p in &at[self.words[rarest]] {
            let top = p + self.len - first;
            for start in next.max(top.saturating_sub(PHRASE_SLOP))..=top {
                if self.fits(at, &order, start, &mut cursors) {
                    return true;
                }
            }
            next = top + 1;
        }
        false
    }
}

/// The distinct words of a query and the distinct tokens of those words.
struct Phrases {
    ids: HashMap<Word, usize>,
    list: Vec<Phrase>,
    words: HashMap<String, usize, FixedState>,
}

impl Phrases {
    fn new<'t>(terms: impl IntoIterator<Item = &'t Word>) -> Phrases {
        let mut phrases = Phrases {
            ids: HashMap::new(),
            list: Vec::new(),
            words: HashMap::default(),
        };
        for term in terms {
            if phrases.ids.contains_key(term) {
                continue;
            }
            phrases.ids.insert(term.clone(), phrases.list.len());
            let phrase = Phrase::new(term, &mut phrases.words);
            phrases.list.push(phrase);
        }
        phrases
    }

    /// Marks in `found` each word that `field` holds, from one pass over its tokens that
    /// keeps the positions of each distinct query token once. `at` is room for the positions
    /// that the call clears and reuses.
    fn find_in(&self, field: &str, found: &mut [bool], at: &mut Vec<Vec<usize>>) {
        at.resize_with(self.words.len(), Vec::new);
        at.iter_mut().for_each(Vec::clear);
        each_token(field, |token| {
            if let Some(&w) = self.words.get(token.word) {
                at[w].push(token.at);
            }
            if token.stemmed != token.word
                && let Some(&w) = self.words.get(token.stemmed)
            {
                at[w].push(token.at);
            }
        });
        for (found, phrase) in found.iter_mut().zip(&self.list) {
            *found = *found || phrase.placed(at);
        }
    }
}

pub(crate) fn is_sha(term: &str) -> bool {
    (7..=40).contains(&term.len())
        && term
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn pull_commits(
    git: &Git,
    tx: &Tx,
    histories: &RefCell<Histories>,
    i: &Issue,
    p: &Pull,
) -> Vec<ObjectId> {
    let (Ok(head), Ok(base)) = (
        p.head.sha.parse::<ObjectId>(),
        hubdouble_api_pulls::diff_base(git, tx, i),
    ) else {
        return Vec::new();
    };
    histories
        .borrow_mut()
        .entry((i.repo_id, base))
        .or_insert_with(|| Ancestry::new(i.repo_id, base))
        .newest_outside(tx, git, head, PULL_COMMITS)
        .unwrap_or_default()
}

fn has_hex_prefix(id: &ObjectId, prefix: &str) -> bool {
    let nibbles = id.0.iter().flat_map(|&byte| [byte >> 4, byte & 0xf]);
    prefix
        .chars()
        .zip(nibbles)
        .all(|(c, nibble)| char::from_digit(u32::from(nibble), 16) == Some(c))
}

fn sources<'t>(tx: &'t Tx, i: &'t Issue, scope: QueryScope) -> Sources<'t> {
    let title = scope.title.then_some((Field::Title, i.title.as_str()));
    let body = scope
        .body
        .then(|| (Field::Body, i.body.as_deref().unwrap_or_default()));
    let comments = scope.comments.then(|| {
        tx.table::<IssueComments>()
            .children(i.id)
            .map(|c| c.body.as_str())
            .chain(review_comments(tx, i).map(|(_, body)| body))
            .chain(review_bodies(tx, i))
            .map(|body| (Field::Comments, body))
    });
    Box::new(
        title
            .into_iter()
            .chain(body)
            .chain(comments.into_iter().flatten()),
    )
}

type Sources<'t> = Box<dyn Iterator<Item = (Field, &'t str)> + 't>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Title,
    Body,
    Comments,
}

fn field_text(field: Field, text: &str) -> Cow<'_, str> {
    if field == Field::Title {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(plain_text(text).text)
    }
}

struct Text<'a> {
    tx: &'a Tx,
    git: &'a Git,
    scope: QueryScope,
    issue: &'a Issue,
    phrases: &'a Phrases,
    histories: &'a RefCell<Histories>,
    unread: Option<Sources<'a>>,
    commits: Option<Vec<ObjectId>>,
    found: [Vec<bool>; 3],
    places: Vec<Vec<usize>>,
}

impl Text<'_> {
    fn has(&mut self, term: &Word) -> bool {
        let Some(&id) = self.phrases.ids.get(term) else {
            return false;
        };
        let holds = |found: &[bool]| found.get(id) == Some(&true);
        self.found.iter().any(|found| holds(found)) || self.read_until(holds)
    }

    fn in_one_field(&mut self, words: &[Word]) -> bool {
        let phrases = self.phrases;
        let ids: Vec<usize> = words
            .iter()
            .filter_map(|w| phrases.ids.get(w).copied())
            .collect();
        if ids.len() < words.len() {
            return false;
        }
        let holds = |found: &[bool]| ids.iter().all(|&id| found.get(id) == Some(&true));
        self.found.iter().any(|found| holds(found)) || self.read_until(holds)
    }

    fn read_until(&mut self, holds: impl Fn(&[bool]) -> bool) -> bool {
        let (tx, i, scope, phrases) = (self.tx, self.issue, self.scope, self.phrases);
        let unread = self.unread.get_or_insert_with(|| sources(tx, i, scope));
        for (field, text) in unread.by_ref() {
            let found = &mut self.found[field as usize];
            found.resize(phrases.list.len(), false);
            phrases.find_in(&field_text(field, text), found, &mut self.places);
            if holds(found) {
                return true;
            }
        }
        false
    }

    fn in_commits(&mut self, shas: &[&str]) -> bool {
        let (git, tx, i, histories) = (self.git, self.tx, self.issue, self.histories);
        let Some(p) = i.pull.as_ref() else {
            return false;
        };
        let merged = p
            .merge_commit_sha
            .as_deref()
            .filter(|_| p.merged_at.is_some());
        shas.iter().any(|&sha| {
            p.head.sha.starts_with(sha)
                || merged.is_some_and(|merge| merge.starts_with(sha))
                || (git.has_commit_prefix(tx, i.repo_id, sha)
                    && self
                        .commits
                        .get_or_insert_with(|| pull_commits(git, tx, histories, i, p))
                        .iter()
                        .any(|commit| has_hex_prefix(commit, sha)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(text: &str) -> Word {
        Word {
            text: text.to_owned(),
            quoted: true,
        }
    }

    fn found(haystack: &str, query: &str) -> bool {
        let mut found = [false];
        Phrases::new([&quoted(query)]).find_in(haystack, &mut found, &mut Vec::new());
        found[0]
    }

    fn public_repo(id: i64, owner_id: i64) -> Repo {
        Repo {
            id,
            node_id: format!("R_{id}"),
            owner_id,
            name: "repo".to_owned(),
            description: None,
            homepage: None,
            language: None,
            topics: Vec::new(),
            visibility: Visibility::Public,
            fork_of: None,
            default_branch: "main".to_owned(),
            archived: false,
            disabled: false,
            is_template: false,
            has_issues: true,
            has_projects: false,
            has_wiki: false,
            has_discussions: false,
            allow_merge_commit: true,
            allow_squash_merge: true,
            allow_rebase_merge: true,
            squash_merge_commit_title: hubdouble_model::SquashMergeCommitTitle::CommitOrPrTitle,
            squash_merge_commit_message: hubdouble_model::SquashMergeCommitMessage::CommitMessages,
            allow_auto_merge: false,
            delete_branch_on_merge: false,
            collaborators: Vec::new(),
            created_at: hubdouble_model::Timestamp::SEED,
            updated_at: hubdouble_model::Timestamp::SEED,
            pushed_at: None,
        }
    }

    #[test]
    fn issue_statuses_are_known_only_in_a_scope_of_organizations_and_their_repositories() {
        // Given an organization and a user that each own a public repository, as `jquery` and
        // `octocat` do on GitHub
        let store = hubdouble_store::StoreBuilder::new().build();
        let seeded = store.update(|tx| {
            for (id, login, kind) in [
                (1, "org", AccountKind::Organization),
                (2, "user", AccountKind::User),
            ] {
                tx.table_mut::<Accounts>().insert(Account {
                    id,
                    node_id: format!("A_{id}"),
                    login: login.to_owned(),
                    kind,
                    ..Account::ghost()
                })?;
                tx.table_mut::<Repos>().insert(public_repo(id + 10, id))?;
            }
            Ok(())
        });
        assert!(seeded.is_ok());

        // When anonymous REST queries name scopes of them, of names that do not exist, of
        // negated names alone, or no scope
        let scoped = |text: &str| {
            store.view(|tx| {
                Ok(organization_scope(
                    tx,
                    &Actor::Anonymous,
                    &Query::parse_rest(text),
                ))
            })
        };

        // Then only a scope that names organizations and their repositories alone knows
        // issue statuses, as GitHub's validation error of an unknown `status:` tells
        for (text, known) in [
            ("repo:org/repo status:zzz", true),
            ("org:org status:zzz", true),
            ("user:org status:zzz", true),
            ("repo:org/repo -repo:org/repo status:zzz", true),
            ("status:zzz", false),
            ("status:zzz -repo:org/repo", false),
            ("user:user status:zzz", false),
            ("org:user status:zzz", false),
            ("repo:user/repo status:zzz", false),
            ("repo:org/repo repo:user/repo status:zzz", false),
            ("repo:user/repo org:org status:zzz", false),
            ("user:user user:org status:zzz", false),
            ("repo:org/nothing status:zzz", false),
            ("org:nothing status:zzz", false),
        ] {
            assert_eq!(scoped(text).ok(), Some(known), "{text}");
        }
    }

    #[test]
    fn one_pass_over_each_field_finds_every_phrase_only_inside_one_field() {
        // Given five query phrases, and two fields that hold a and b only apart
        let words = ["spec", "best practices", "a b", "specific", "practice best"].map(quoted);
        let phrases = Phrases::new(&words);
        let fields = ["The specs of a", "b and best practice"];

        // When the fields are read in turn
        let (mut found, mut places) = (vec![false; 5], Vec::new());
        for field in fields {
            phrases.find_in(field, &mut found, &mut places);
        }

        // Then spec finds specs and practice best finds best practice by their KStem forms,
        // best practices finds no practice, specific is not there, and a and b in two fields
        // are no phrase, as live searches of these words show
        assert_eq!(found, [true, false, false, false, true]);
    }

    #[test]
    fn the_words_of_an_ascii_text_are_its_unicode_words() {
        // Given every text of up to five characters from letters, digits and the ASCII
        // characters that the Unicode word rules join or break on
        let alphabet = b"aZ1_:.',; \"-\r\n";
        let mut bytes = Vec::new();
        for len in 0..=5u32 {
            for mut n in 0..alphabet.len().pow(len) {
                bytes.clear();
                for _ in 0..len {
                    bytes.push(alphabet[n % alphabet.len()]);
                    n /= alphabet.len();
                }
                let text = std::str::from_utf8(&bytes).unwrap();

                // When its words are read
                let mut words = Vec::new();
                each_word(text, |start, word| words.push((start, word)));

                // Then they are the words and offsets that unicode-segmentation gives
                let expected: Vec<(usize, &str)> = text.unicode_word_indices().collect();
                assert_eq!(words, expected, "{text:?}");
            }
        }
    }

    #[test]
    fn a_folded_word_is_its_full_lower_case_with_curly_quotes_made_straight() {
        // Given words whose lower case Unicode gives by context or as more characters, and
        // words with curly quotes
        for (written, expected) in [
            ("ΟΔΟΣ", "\u{3bf}\u{3b4}\u{3bf}\u{3c2}"),
            ("ΣΟΦΙΑ", "\u{3c3}\u{3bf}\u{3c6}\u{3b9}\u{3b1}"),
            ("İstanbul", "i\u{307}stanbul"),
            ("STRAẞE", "straße"),
            ("Doesn’t", "doesn't"),
            ("‘Ok’", "'ok'"),
        ] {
            // When the word is folded
            let folded = folded(written);

            // Then it is the lower case that Unicode gives, a final sigma as ς, with ' for ‘ and ’
            assert_eq!(folded, expected, "{written}");
        }
    }

    #[test]
    fn a_query_word_finds_the_words_whose_kstem_it_is() {
        // Given the words of live atom/language-toml and octocat/Hello-World searches and their
        // text matches: `spec` found `specs` and not `specific`, `specs` did not find `spec`,
        // `fix` found `fixes` and not the title `fixed dates`, `practice` found `practices` and
        // `practicing` and not `practising`, `practices` found only `practices`, `code` found
        // `coders` and `coding` and not `codebase`, and `link` found `linked` and `linker` and
        // not `links`

        // Then each finds what GitHub found
        assert!(found("add specs", "spec"));
        assert!(!found("a specific case", "spec"));
        assert!(!found("the spec file", "specs"));
        assert!(!found("fixed dates", "fix"));
        assert!(found("more fixes", "fix"));
        assert!(found("best practices", "practice"));
        assert!(found("practicing the flow", "practice"));
        assert!(!found("practising the flow", "practice"));
        assert!(!found("a practice run", "practices"));
        assert!(!found("practicing the flow", "practices"));
        assert!(found("for coders", "code"));
        assert!(found("coding style", "code"));
        assert!(!found("the codebase", "code"));
        assert!(found("linked issue", "link"));
        assert!(found("as linker script", "link"));
        assert!(!found("links to the page", "link"));
        assert!(found("changed line endings by accident", "line endings"));
    }

    #[test]
    fn a_quoted_phrase_finds_its_words_within_a_slop_of_ten() {
        // Given live octocat/Hello-World searches: "license follow" found the words 9 and 10
        // positions from a phrase match and not 11, and "practices best" found "best
        // practices" and "practices. Source: Best"
        let apart = |gap: usize| format!("license {} follow", "x ".repeat(gap));

        // Then the phrase holds up to a slop of 10, in either order
        assert!(found(&apart(0), "license follow"));
        assert!(found(&apart(10), "license follow"));
        assert!(!found(&apart(11), "license follow"));
        assert!(found("follow x x x x x x x x license", "license follow"));
        assert!(!found("follow x x x x x x x x x license", "license follow"));
        assert!(found("best practices", "practices best"));
        assert!(found("control practices. Source: Best", "practices best"));
        assert!(!found("the end", "the the"));
        assert!(found("the end of the line", "the the"));
    }

    #[test]
    fn a_repeated_phrase_word_takes_its_own_position_within_the_slop() {
        // Given Lucene's sloppy phrase matcher, which gives each place of a repeated phrase
        // word its own position and holds all the places within the slop at once
        let middle = "one two three four five six seven eight nine ten eleven";
        let phrase = format!("the {middle} the");

        // Then two positions of a word do not fill two places 12 apart when each fits only
        // the same place, and do when each fits its own place
        assert!(found(&phrase, &phrase));
        assert!(!found(&format!("the the {middle}"), &phrase));
        assert!(!found(&format!("{middle} the the"), &phrase));
        assert!(found(&format!("the {middle} x the"), &phrase));
        assert!(found("the the the", "the the the"));
        assert!(!found("the the x", "the the the"));
        assert!(found("the x the x x the", "the the the"));
    }

    #[test]
    fn one_token_fills_the_places_of_two_phrase_words_that_it_holds() {
        // Given a token that holds one phrase word as written and another as its KStem form,
        // and Lucene's sloppy phrase matcher, which keeps places apart only for the same term
        // Then the token fills both places, and a repeated word still needs two tokens
        assert!(found("practices", "practices practice"));
        assert!(!found("practices", "practices practices"));
    }

    #[test]
    fn a_mention_is_a_whole_handle() {
        // Given texts that name a user with and without a word boundary
        assert!(mentions("thanks @Caleb531, merged", "@caleb531"));
        assert!(!mentions("thanks @caleb5310", "@caleb531"));
        assert!(!mentions("thanks @mona-cat_octo", "@mona-cat"));
        assert!(mentions("thanks @mona-cat_octo", "@mona-cat_octo"));
        assert!(!mentions("thanks @caleb531.next", "@caleb531"));
        assert!(mentions("thanks @caleb531..next", "@caleb531"));
        assert!(mentions("thanks @caleb531.", "@caleb531"));
        assert!(!mentions("mail a@caleb531.dev", "@caleb531"));
        assert!(!mentions("thanks _@caleb531", "@caleb531"));
        assert!(mentions("thanks -@caleb531", "@caleb531"));
        assert!(mentions("see acme/@caleb531", "@caleb531"));
        assert!(!mentions("see @acme/ops", "@acme"));
        assert!(mentions("ask @acme/ops", "@acme/ops"));
    }
}
