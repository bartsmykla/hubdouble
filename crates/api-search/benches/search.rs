use std::hint::black_box;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::header::ACCEPT;
use http::{HeaderMap, HeaderValue, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{EntryMode, FileChange, GitBuilder, ReadJobs, Signature};
use hubdouble_gql::{Registry, Request, execute};
use hubdouble_model::{
    Account, AccountKind, Issue, IssueComment, IssueState, ManualClock, Pull, PullRef, Repo,
    Review, ReviewState, Team, TeamMember, TeamPrivacy, TeamRole, Timestamp, Visibility, node_id,
};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query};
use hubdouble_store::{Accounts, IssueComments, Issues, Repos, Reviews, StoreBuilder, Teams};
use serde_json::json;

const QUERY: &str = "query($query: String!, $first: Int!) {
  search(query: $query, type: ISSUE, first: $first) { issueCount nodes { __typename } }
}";

fn account() -> Account {
    Account {
        id: 1,
        node_id: node_id::entity(node_id::ORGANIZATION, 1),
        login: "acme".into(),
        kind: AccountKind::Organization,
        name: None,
        email: None,
        company: None,
        blog: None,
        location: None,
        bio: None,
        twitter_username: None,
        description: None,
        site_admin: false,
        verified_email: true,
        sso_enforced: false,
        app_id: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
    }
}

fn repo() -> Repo {
    Repo {
        id: 2,
        node_id: node_id::entity(node_id::REPOSITORY, 2),
        owner_id: 1,
        name: "repo".into(),
        description: None,
        homepage: None,
        language: None,
        topics: Vec::new(),
        visibility: Visibility::Public,
        fork_of: None,
        default_branch: "main".into(),
        archived: false,
        disabled: false,
        is_template: false,
        has_issues: true,
        has_projects: false,
        has_wiki: false,
        has_discussions: false,
        allow_merge_commit: true,
        allow_squash_merge: false,
        allow_rebase_merge: false,
        squash_merge_commit_title: hubdouble_model::SquashMergeCommitTitle::CommitOrPrTitle,
        squash_merge_commit_message: hubdouble_model::SquashMergeCommitMessage::CommitMessages,
        allow_auto_merge: false,
        delete_branch_on_merge: false,
        collaborators: Vec::new(),
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED,
        pushed_at: None,
    }
}

fn issue(number: i64) -> Issue {
    let id = 100 + number;
    let pull = (number % 2 == 0).then(|| Pull {
        id: 10_000 + number,
        node_id: node_id::entity(node_id::PULL_REQUEST, 10_000 + number),
        head: PullRef {
            repo_id: Some(2),
            ref_name: if number % 4 == 0 {
                format!("prompts/proposal-{number}")
            } else {
                format!("feature-{number}")
            },
            sha: "0".repeat(40),
        },
        base: PullRef {
            repo_id: Some(2),
            ref_name: "main".into(),
            sha: "0".repeat(40),
        },
        draft: false,
        merged_at: None,
        merge_commit_sha: None,
        merged_by: None,
        mergeable: None,
        rebaseable: None,
        maintainer_can_modify: false,
        requested_reviewers: Vec::new(),
        requested_teams: Vec::new(),
    });
    Issue {
        id,
        node_id: node_id::entity(node_id::ISSUE, id),
        repo_id: 2,
        number,
        title: format!("Item {number}"),
        body: None,
        user_id: 1,
        state: IssueState::Open,
        state_reason: None,
        locked: false,
        active_lock_reason: None,
        label_ids: Vec::new(),
        assignee_ids: Vec::new(),
        closed_by: None,
        created_at: Timestamp::SEED,
        updated_at: Timestamp::SEED.plus_seconds(number),
        closed_at: None,
        last_edited_at: None,
        pull,
    }
}

struct World {
    gql: Registry,
    rest: hubdouble_rest::Registry,
    store: hubdouble_store::Store,
    git: hubdouble_git::Git,
    clock: ManualClock,
    urls: Urls,
}

fn world(body: Option<&str>, issues: i64) -> World {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut gql = Registry::new();
    let mut rest = hubdouble_rest::Registry::new();
    let mut r = Registrar {
        store: &mut builder,
        git: &mut git,
        rest: &mut rest,
        gql: &mut gql,
        admin: &mut Admin::new(),
    };
    hubdouble_api_search::register(&mut r);
    hubdouble_api_issues::register(&mut r);
    hubdouble_api_pulls::register_tables(r.store);
    r.gql.object::<Issue>("PullRequest");
    let git = git.build();
    let store = builder.build();
    let urls = store
        .update_quiet(|tx| {
            tx.table_mut::<Accounts>().insert(account())?;
            tx.table_mut::<Repos>().insert(repo())?;
            for number in 1..=issues {
                tx.table_mut::<Issues>().insert(Issue {
                    body: body.map(str::to_owned),
                    ..issue(number)
                })?;
            }
            Ok(Urls::new(tx.config(), ""))
        })
        .unwrap_or_else(|e| panic!("seed the benchmark issues: {e:?}"));
    World {
        gql,
        rest,
        store,
        git,
        clock: ManualClock::new(Timestamp::SEED),
        urls,
    }
}

fn markdown_body() -> String {
    let part = "## Summary\n\nThe parser \"fails\" on a table cell that holds a pipe, as \
                <code>a | b</code> shows.\n\n- [x] Read the spec\n- [ ] Write the test\n\n\
                | case | result |\n| --- | --- |\n| `a \\| b` | fails |\n\n```rust\nfn main() \
                {}\n```\n\n1. Open the file\n2. Save it\n\n";
    format!("{}The grammar is wrong.", part.repeat(8))
}

fn graphql_search(c: &mut Criterion, name: &str, query: &str, world: &World) {
    let variables = json!({"query": query, "first": 50});
    let variables =
        hubdouble_gql::Variables::from(variables.as_object().cloned().unwrap_or_default());
    c.bench_function(name, |b| {
        b.iter(|| {
            let answer = execute(
                &world.gql,
                &world.store,
                &world.git,
                &Actor::Anonymous,
                Request {
                    query: QUERY,
                    operation_name: None,
                    variables: &variables,
                    clock: &world.clock,
                    urls: &world.urls,
                    request_id: "",
                },
            );
            black_box(answer)
        });
    });
}

fn rest_search(c: &mut Criterion, name: &str, query: &str, headers: &HeaderMap, world: &World) {
    let path = "/search/issues";
    let route = world
        .rest
        .route(&Method::GET, path)
        .unwrap_or_else(|| panic!("{path}"));
    let entry = route.entry.unwrap_or_else(|| panic!("{path}"));
    let query = Query::parse(query);
    let body = Bytes::new();
    c.bench_function(name, |b| {
        b.iter(|| {
            let reply = world
                .store
                .view(|tx| {
                    let read_jobs = ReadJobs::default();
                    let mut ctx = Ctx::new(Parts {
                        operation_id: entry.operation_id,
                        path,
                        params: &route.params,
                        query: &query,
                        headers,
                        body: &body,
                        actor: &Actor::Anonymous,
                        repo: None,
                        git: &world.git,
                        read_jobs: &read_jobs,
                        access: Access::Read(tx),
                        clock: &world.clock,
                        urls: &world.urls,
                    });
                    (entry.handler)(&mut ctx)
                })
                .unwrap_or_else(|e| panic!("{e}"));
            black_box(reply)
        });
    });
}

fn qualifier_searches(c: &mut Criterion, items: &World) {
    let qualifiers: Vec<String> = (0..10_000)
        .map(|i| format!("comments:>={i} head:h{i}"))
        .collect();
    graphql_search(
        c,
        "search with 20000 qualifiers",
        &format!("repo:acme/repo {}", qualifiers.join(" ")),
        items,
    );
    let ranges: Vec<String> = (0..2_000)
        .map(|i| format!("comments:{i}..1_000_000 created:2011-05-09T19:00:00.123+01:00..*"))
        .collect();
    graphql_search(
        c,
        "search 1 item with 4000 count and date ranges",
        &format!("repo:acme/repo {}", ranges.join(" ")),
        &world(None, 1),
    );
}

fn unscoped_search(c: &mut Criterion) {
    let spread = world(None, 1);
    spread
        .store
        .update_quiet(|tx| {
            for id in 1_000_000..1_100_000 {
                tx.table_mut::<Repos>().insert(Repo {
                    id,
                    node_id: node_id::entity(node_id::REPOSITORY, id),
                    name: format!("repo{id}"),
                    ..repo()
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the benchmark repositories: {e:?}"));
    rest_search(
        c,
        "GET /search/issues a word without a repository qualifier beside 100000 repositories",
        "q=grammar&per_page=50",
        &HeaderMap::new(),
        &spread,
    );
}

fn linked_search(c: &mut Criterion) {
    let linked = world(None, 20_000);
    linked
        .store
        .update_quiet(|tx| {
            for number in (2..=20_000).step_by(2) {
                tx.table_mut::<Issues>().replace(Issue {
                    body: Some(format!("Fixes #{}", number - 1)),
                    ..issue(number)
                })?;
            }
            tx.table_mut::<Repos>().insert(Repo {
                id: 3,
                node_id: node_id::entity(node_id::REPOSITORY, 3),
                name: "other".into(),
                ..repo()
            })?;
            for number in 1..=10 {
                let id = 2_000_000 + number;
                tx.table_mut::<Issues>().insert(Issue {
                    id,
                    node_id: node_id::entity(node_id::ISSUE, id),
                    repo_id: 3,
                    pull: None,
                    ..issue(number)
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the benchmark links: {e:?}"));
    graphql_search(
        c,
        "search linked:pr in a repository of 10 issues beside 10000 closing pull requests",
        "repo:acme/other linked:pr",
        &linked,
    );

    let named = world(None, 2_000);
    named
        .store
        .update_quiet(|tx| {
            let body: Vec<String> = (1..2_000)
                .step_by(2)
                .map(|n| format!("fixes #{n}"))
                .collect();
            tx.table_mut::<Issues>().replace(Issue {
                body: Some(body.join(" ")),
                ..issue(2)
            })?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the benchmark links: {e:?}"));
    graphql_search(
        c,
        "search linked:pr over 1000 issues that one pull request body names",
        "repo:acme/repo is:issue linked:pr",
        &named,
    );

    let elsewhere = world(None, 10);
    elsewhere
        .store
        .update_quiet(|tx| {
            for n in 0..10_000 {
                let repo_id = 1_000 + n;
                tx.table_mut::<Repos>().insert(Repo {
                    id: repo_id,
                    node_id: node_id::entity(node_id::REPOSITORY, repo_id),
                    name: format!("fork-{n}"),
                    ..repo()
                })?;
                let id = 3_000_000 + n;
                let mut pull = issue(2);
                if let Some(p) = pull.pull.as_mut() {
                    p.id = 4_000_000 + n;
                    p.node_id = node_id::entity(node_id::PULL_REQUEST, p.id);
                }
                tx.table_mut::<Issues>().insert(Issue {
                    id,
                    node_id: node_id::entity(node_id::ISSUE, id),
                    repo_id,
                    number: 1,
                    body: Some("Fixes #1".into()),
                    ..pull
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the benchmark links: {e:?}"));
    graphql_search(
        c,
        "search linked:pr in a repository of 10 items beside 10000 repositories that close their #1",
        "repo:acme/repo linked:pr",
        &elsewhere,
    );
}

fn bench(c: &mut Criterion) {
    let items = world(None, 1000);
    graphql_search(
        c,
        "search proposals of 1000 items",
        "repo:acme/repo is:pr head:prompts/proposal- sort:updated-desc",
        &items,
    );
    qualifier_searches(c, &items);
    rest_search(
        c,
        "GET /search/issues proposals of 1000 items",
        "q=repo:acme/repo+is:pr+head:prompts/proposal-&sort=updated&per_page=50",
        &HeaderMap::new(),
        &items,
    );

    let bodies = world(Some(&markdown_body()), 1000);
    graphql_search(
        c,
        "search a word in 1000 Markdown bodies",
        "repo:acme/repo grammar",
        &bodies,
    );
    graphql_search(
        c,
        "search a word in the titles of 1000 items with Markdown bodies",
        "repo:acme/repo item",
        &bodies,
    );
    let words: Vec<String> = (0..63).map(|n| format!("a{n}")).collect();
    graphql_search(
        c,
        "search 64 words whose first misses in 1000 Markdown bodies",
        &format!("repo:acme/repo zz {}", words.join(" ")),
        &bodies,
    );
    graphql_search(
        c,
        "search a word and an OR without its second word in 1000 Markdown bodies",
        "repo:acme/repo zz OR",
        &bodies,
    );
    graphql_search(
        c,
        "search 3 runs of words between NOT words in 1000 Markdown bodies",
        "repo:acme/repo parser fails NOT zz table cell NOT yy spec test",
        &bodies,
    );
    let mut text_match = HeaderMap::new();
    text_match.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github.text-match+json"),
    );
    rest_search(
        c,
        "GET /search/issues a word in 1000 Markdown bodies with text matches",
        "q=repo:acme/repo+grammar&per_page=50",
        &text_match,
        &bodies,
    );

    graphql_search(
        c,
        "search a word in a body of 32768 list items",
        "repo:acme/repo grammar",
        &world(Some(&"-\n".repeat(32_768)), 1),
    );
    graphql_search(
        c,
        "search a word in a body of 100 nested list items",
        "repo:acme/repo grammar",
        &world(
            Some(&format!(
                "{}{}",
                "999999999. ".repeat(100),
                "a ".repeat(32_000)
            )),
            1,
        ),
    );
    rest_search(
        c,
        "GET /search/issues a word in a body of 3000 nested list items with text matches",
        "q=repo:acme/repo+grammar",
        &text_match,
        &world(
            Some(&format!(
                "{}grammar {}",
                "- ".repeat(3_000),
                "a ".repeat(29_000)
            )),
            1,
        ),
    );
    unscoped_search(c);
    linked_search(c);
    phrases(c, &text_match);
    comment_search(c, &text_match);
    sha_search(c, 250);
    sha_search(c, 10_000);
    base_sha_search(c, 1);
    base_sha_search(c, 250);
}

fn review_search(c: &mut Criterion) {
    let items = world(None, 1000);
    items
        .store
        .update_quiet(|tx| {
            tx.table_mut::<Accounts>().insert(Account {
                id: 5_000_000,
                node_id: node_id::entity(node_id::USER, 5_000_000),
                login: "reviewer".into(),
                kind: AccountKind::User,
                ..account()
            })?;
            for t in 1..=5_000_i64 {
                tx.table_mut::<Teams>().insert(Team {
                    id: 1_000_000 + t,
                    node_id: node_id::entity(node_id::TEAM, 1_000_000 + t),
                    org_id: 1,
                    name: format!("team-{t}"),
                    slug: format!("team-{t}"),
                    description: None,
                    privacy: TeamPrivacy::Closed,
                    notifications_enabled: true,
                    parent_id: None,
                    members: (0..10)
                        .map(|m| 2_000_000 + t * 10 + m)
                        .chain([5_000_000])
                        .map(|user_id| TeamMember {
                            user_id,
                            role: TeamRole::Member,
                        })
                        .collect(),
                    repos: Vec::new(),
                    created_at: Timestamp::SEED,
                    updated_at: Timestamp::SEED,
                })?;
            }
            for number in (2..=1_000_i64).step_by(2) {
                for k in 0..3 {
                    let id = 3_000_000 + number * 3 + k;
                    tx.table_mut::<Reviews>().insert(Review {
                        id,
                        node_id: node_id::entity(node_id::REVIEW, id),
                        repo_id: 2,
                        issue_id: 100 + number,
                        user_id: 4_000_000 + k,
                        body: String::new(),
                        state: ReviewState::Approved,
                        commit_id: None,
                        submitted_at: Some(Timestamp::SEED),
                        created_at: Timestamp::SEED,
                        last_edited_at: None,
                    })?;
                }
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the teams and reviews: {e:?}"));
    graphql_search(
        c,
        "search pulls of no review among 500 pulls of 3 reviews in an organization of 5000 teams",
        "repo:acme/repo is:pr review:none",
        &items,
    );
    graphql_search(
        c,
        "search pulls that ask a review of a user in 5000 teams among 500 pulls without team requests",
        "repo:acme/repo is:pr review-requested:reviewer",
        &items,
    );
}

fn comment_search(c: &mut Criterion, text_match: &HeaderMap) {
    let world = world(None, 1);
    let other = markdown_body().replace("grammar", "wording");
    world
        .store
        .update_quiet(|tx| {
            for n in 1..=1000 {
                let id = tx.next_id();
                let last = if n == 1000 { " grammar" } else { "" };
                tx.table_mut::<IssueComments>().insert(IssueComment {
                    id,
                    node_id: node_id::entity(node_id::ISSUE_COMMENT, id),
                    repo_id: 2,
                    issue_id: 101,
                    user_id: 1,
                    body: format!("{other}{last}"),
                    via_app_id: None,
                    created_at: Timestamp::SEED,
                    updated_at: Timestamp::SEED,
                    last_edited_at: None,
                })?;
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the benchmark comments: {e:?}"));
    graphql_search(
        c,
        "search a title word of 1 item with 1000 Markdown comments",
        "repo:acme/repo item",
        &world,
    );
    rest_search(
        c,
        "GET /search/issues a word in the last of 1000 Markdown comments with text matches",
        "q=repo:acme/repo+in:comments+grammar",
        text_match,
        &world,
    );
}

fn phrases(c: &mut Criterion, text_match: &HeaderMap) {
    graphql_search(
        c,
        "search a phrase of 100 repeated words that misses in a body of 29400 words",
        &format!("repo:acme/repo \"{}{}\"", "a ".repeat(50), "b ".repeat(50)),
        &world(
            Some(&format!("{}{}", "a ".repeat(49), "b ".repeat(49)).repeat(300)),
            1,
        ),
    );
    graphql_search(
        c,
        "search a phrase of 124 words that fails at its last words in a body of 32768 words",
        &format!(
            "repo:acme/repo \"{}{}\"",
            "a b ".repeat(50),
            "a ".repeat(24)
        ),
        &world(Some(&"a b ".repeat(16_384)), 1),
    );
    rest_search(
        c,
        "GET /search/issues a phrase of 100 repeated words in a body of 30000 words with text matches",
        &format!(
            "q=repo:acme/repo+%22{}+{}%22",
            ["a"; 50].join("+"),
            ["b"; 50].join("+")
        ),
        text_match,
        &world(
            Some(&format!("{}{}", "a ".repeat(50), "b ".repeat(50)).repeat(300)),
            1,
        ),
    );
    rest_search(
        c,
        "GET /search/issues a phrase of one word 127 times in a body of 32768 words with text matches",
        &format!("q=repo:acme/repo+%22{}%22", ["a"; 127].join("+")),
        text_match,
        &world(Some(&"a ".repeat(32_768)), 1),
    );
    let quoted: Vec<String> = (2..=14)
        .map(|n| format!("%22{}%22", vec!["x"; n].join("+")))
        .collect();
    rest_search(
        c,
        "GET /search/issues 13 phrases of 2 to 14 times one word in a body of 32768 words with text matches",
        &format!("q=repo:acme/repo+{}", quoted.join("+")),
        text_match,
        &world(Some(&"x ".repeat(32_768)), 1),
    );
    rest_search(
        c,
        "GET /search/issues a phrase of 54 words that each body word holds in a body of 13107 words with text matches",
        &format!("q=repo:acme/repo+%22{}%22", ["lot+lots"; 27].join("+")),
        text_match,
        &world(Some(&"lots ".repeat(13_107)), 1),
    );
    let words: Vec<String> = (0..64).map(|n| format!("a{n}")).collect();
    rest_search(
        c,
        "GET /search/issues 64 words in a body of 32768 words with text matches",
        &format!("q=repo:acme/repo+{}", words.join("+")),
        text_match,
        &world(Some(&format!("{} ", words.join(" ")).repeat(512)), 1),
    );
    let phrases: Vec<String> = (0..5).map(|n| format!("%22a+b{n}%22")).collect();
    rest_search(
        c,
        "GET /search/issues 5 phrases that share a word of a body of 32768 words and miss with text matches",
        &format!("q=repo:acme/repo+{}+OR+a", phrases.join("+OR+")),
        text_match,
        &world(Some(&"a ".repeat(32_768)), 1),
    );
    let query: Vec<String> = ('a'..='m')
        .map(|letter| format!("\"specs {letter}\" \"spec {letter}\""))
        .collect();
    graphql_search(
        c,
        "search 13 phrases with specs and 13 with spec in a body of 10833 specs",
        &format!("repo:acme/repo {}", query.join(" ")),
        &world(Some(&"specs ".repeat(10_833)), 1),
    );
}

fn sha_search(c: &mut Criterion, pull_commits: usize) {
    let world = world(None, 2);
    let sig = Signature::seed();
    world
        .store
        .update_quiet(|tx| {
            let note = |n: usize| FileChange::Write {
                path: "note.txt".to_owned(),
                data: n.to_string().into_bytes().into(),
                mode: EntryMode::File,
            };
            let mut tip = None;
            for n in 0..2_000 {
                let base = [note(n)];
                tip = Some(
                    world
                        .git
                        .commit(tx, 2, 1, "main", tip, &base, "base", &sig, &sig, false)?,
                );
            }
            world
                .git
                .update_ref(tx, 2, 1, "refs/heads/topic", None, tip, false)?;
            let mut head = tip;
            for n in 0..pull_commits {
                let topic = [note(n + 2_000)];
                head = Some(
                    world
                        .git
                        .commit(tx, 2, 1, "topic", head, &topic, "topic", &sig, &sig, false)?,
                );
            }
            let mut issue = Issue::clone(
                tx.table::<Issues>()
                    .by_number(2, 2)
                    .unwrap_or_else(|| panic!("the pull request")),
            );
            if let (Some(pull), Some(head)) = (issue.pull.as_mut(), head) {
                pull.head.sha = head.to_string();
            }
            tx.table_mut::<Issues>().replace(issue)?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed the pull request history: {e:?}"));
    graphql_search(
        c,
        &format!(
            "search a commit sha that no commit of a pull request of {pull_commits} commits on \
             2000 base commits has"
        ),
        "repo:acme/repo deadbeef is:pr",
        &world,
    );
}

fn base_sha_search(c: &mut Criterion, pull_commits: i64) {
    let world = world(None, 200);
    let sig = Signature::seed();
    let middle = world
        .store
        .update_quiet(|tx| {
            let note = |n: i64| FileChange::Write {
                path: "note.txt".to_owned(),
                data: n.to_string().into_bytes().into(),
                mode: EntryMode::File,
            };
            let first = world.git.commit(
                tx,
                2,
                1,
                "main",
                None,
                &[note(0)],
                "base",
                &sig,
                &sig,
                false,
            )?;
            let mut tip = first;
            let mut middle = first;
            for n in 1..2_000 {
                tip = world.git.commit(
                    tx,
                    2,
                    1,
                    "main",
                    Some(tip),
                    &[note(n)],
                    "base",
                    &sig,
                    &sig,
                    false,
                )?;
                if n == 1_000 {
                    middle = tip;
                }
            }
            for number in (2..=200_i64).step_by(2) {
                let branch = format!("topic-{number}");
                world.git.update_ref(
                    tx,
                    2,
                    1,
                    &format!("refs/heads/{branch}"),
                    None,
                    Some(first),
                    false,
                )?;
                let mut head = first;
                for n in 0..pull_commits {
                    head = world.git.commit(
                        tx,
                        2,
                        1,
                        &branch,
                        Some(head),
                        &[note(10_000 + number * 1_000 + n)],
                        "topic",
                        &sig,
                        &sig,
                        false,
                    )?;
                }
                let mut issue = Issue::clone(
                    tx.table::<Issues>()
                        .by_number(2, number)
                        .unwrap_or_else(|| panic!("the pull request {number}")),
                );
                if let Some(pull) = issue.pull.as_mut() {
                    pull.head.sha = head.to_string();
                }
                tx.table_mut::<Issues>().replace(issue)?;
            }
            Ok(middle)
        })
        .unwrap_or_else(|e| panic!("seed the pull request histories: {e:?}"));
    let commits = if pull_commits == 1 {
        String::new()
    } else {
        format!("of {pull_commits} commits ")
    };
    graphql_search(
        c,
        &format!(
            "search the sha of a base commit across 100 pull requests {commits}that left a base \
             of 2000 commits at its first"
        ),
        &format!("repo:acme/repo {} is:pr", &middle.to_string()[..7]),
        &world,
    );
}

criterion_group!(benches, bench, review_search);
criterion_main!(benches);
