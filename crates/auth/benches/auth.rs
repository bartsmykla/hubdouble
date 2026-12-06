#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a benchmark fails loudly on a broken fixture"
)]

#[path = "../tests/common/mod.rs"]
#[expect(dead_code, reason = "the benchmark uses part of the test fixture")]
mod common;

use std::hint::black_box;
use std::sync::Arc;

use common::{BOB, CHILD_TEAM, NOW, PRIVATE, UNINSTALLED, app_jwt, bearer, store};
use criterion::{Criterion, criterion_group, criterion_main};
use hubdouble_auth::{Target, authenticate, authorize, repo_role};
use hubdouble_model::{
    Grant, ManualClock, Repo, RepoRole, Requirement, Scope, TeamMember, TeamRepo, TeamRole,
};
use hubdouble_store::{Repos, Store, Teams};

const CREATE_COMMENT: Requirement = Requirement {
    any_of: &[Grant::write("issues"), Grant::write("pull_requests")],
    all_of: &[],
    scope: Scope::Repo,
    scopes: &["repo", "public_repo"],
};

fn bench(c: &mut Criterion) {
    let store = store();
    let clock = ManualClock::new(NOW);
    let token = bearer("ghs_full");
    let jwt = bearer(&app_jwt());
    let installation = store.view(|tx| authenticate(tx, &clock, &token)).unwrap();
    let carol = store
        .view(|tx| authenticate(tx, &clock, &bearer("ghp_carol")))
        .unwrap();
    let repo = store
        .view(|tx| Ok(tx.table::<Repos>().get(PRIVATE).cloned()))
        .unwrap()
        .expect("repo");

    c.bench_function("authenticate an installation token", |b| {
        b.iter(|| store.view(|tx| authenticate(tx, &clock, black_box(&token))));
    });
    c.bench_function("authenticate an App JWT", |b| {
        b.iter(|| store.view(|tx| authenticate(tx, &clock, black_box(&jwt))));
    });
    c.bench_function("authorize an installation on a repository", |b| {
        b.iter(|| {
            store.view(|tx| {
                authorize(
                    tx,
                    &installation,
                    &CREATE_COMMENT,
                    Target::Repo(black_box(&repo)),
                )
            })
        });
    });
    c.bench_function("authorize a user through a parent team", |b| {
        b.iter(|| {
            store.view(|tx| authorize(tx, &carol, &CREATE_COMMENT, Target::Repo(black_box(&repo))))
        });
    });
}

fn chain(depth: i64, member_of_all: bool) -> (Store, Arc<Repo>) {
    let store = store();
    let top = 200;
    store
        .update(|tx| {
            let child = (**tx.table::<Teams>().get(CHILD_TEAM).expect("team")).clone();
            for id in top..=top + depth {
                let mut team = child.clone();
                team.id = id;
                team.node_id = format!("T_{id}");
                team.name = format!("level-{id}");
                team.slug = format!("level-{id}");
                team.parent_id = (id > top).then_some(id - 1);
                team.members.clear();
                if id == top {
                    team.repos.push(TeamRepo {
                        repo_id: UNINSTALLED,
                        role: RepoRole::Write,
                    });
                }
                if member_of_all || id == top + depth {
                    team.members.push(TeamMember {
                        user_id: BOB,
                        role: TeamRole::Member,
                    });
                }
                tx.table_mut::<Teams>().insert(team)?;
            }
            Ok(())
        })
        .unwrap();
    let repo = store
        .view(|tx| Ok(tx.table::<Repos>().get(UNINSTALLED).cloned()))
        .unwrap()
        .expect("repo");
    (store, repo)
}

fn deep(c: &mut Criterion) {
    let (store, repo) = chain(40, false);
    c.bench_function("repo_role through a team 40 levels below the grant", |b| {
        b.iter(|| store.view(|tx| Ok(repo_role(tx, black_box(BOB), black_box(&repo)))));
    });
    let (store, repo) = chain(400, true);
    c.bench_function(
        "repo_role for a member of every team of a 400-team chain",
        |b| {
            b.iter(|| store.view(|tx| Ok(repo_role(tx, black_box(BOB), black_box(&repo)))));
        },
    );
}

criterion_group!(benches, bench, deep);
criterion_main!(benches);
