use std::hint::black_box;
use std::sync::Arc;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use http::{HeaderMap, Method};
use hubdouble_admin::{Admin, Registrar};
use hubdouble_auth::Actor;
use hubdouble_git::{GitBuilder, ReadJobs};
use hubdouble_model::{ManualClock, Timestamp};
use hubdouble_render::Urls;
use hubdouble_rest::{Access, Ctx, Parts, Query, Registry};
use hubdouble_store::StoreBuilder;

const SECTION: &str = "## Install :tada:\n\nRun `cargo install` and see https://example.com/docs, \
    or ask @octocat about #12.\n\n- [x] **build** the *crate*\n- [ ] read [the guide](docs/guide.md)\n\n\
    | name | value |\n|---|:-:|\n| a | `1` |\n\n```rust\nfn main() {}\n```\n\n\
    > [!NOTE]\n> A note with <kbd>keys</kbd>.[^1]\n\n[^1]: The note.\n\n";

fn bench(c: &mut Criterion) {
    let mut builder = StoreBuilder::new();
    let mut git = GitBuilder::new(&mut builder);
    let mut rest = Registry::new();
    hubdouble_api_meta::register(&mut Registrar {
        store: &mut builder,
        rest: &mut rest,
        gql: &mut hubdouble_gql::Registry::new(),
        git: &mut git,
        admin: &mut Admin::new(),
    });
    let clock = Arc::new(ManualClock::new(Timestamp::SEED));
    git.clock(clock.clone());
    let git = git.build();
    let store = builder.build();
    let actor = Actor::Anonymous;
    let headers = HeaderMap::new();
    let query = Query::parse("");
    let urls = store
        .view(|tx| Ok(Urls::new(tx.config(), "")))
        .unwrap_or_else(|e| panic!("{e}"));
    let path = "/markdown";
    let route = rest
        .route(&Method::POST, path)
        .unwrap_or_else(|| panic!("{path}"));
    let entry = route.entry.unwrap_or_else(|| panic!("{path}"));

    let unfinished = format!("<div {}", "<a ".repeat(130_000));
    let mentions = "@octocat acme/public#1 ".repeat(17_000);
    for (name, mode, text) in [
        ("a_file_of_20_sections", "markdown", SECTION.repeat(20)),
        ("a_comment_of_20_sections", "gfm", SECTION.repeat(20)),
        ("a_comment_of_one_section", "gfm", SECTION.to_owned()),
        ("390_kib_of_unfinished_tags", "markdown", unfinished),
        ("390_kib_of_mentions_and_references", "gfm", mentions),
    ] {
        let request = serde_json::json!({"text": text, "mode": mode});
        let body = Bytes::from(request.to_string());
        c.bench_function(&format!("render_{name}"), |b| {
            b.iter(|| {
                store
                    .view(|tx| {
                        let read_jobs = ReadJobs::default();
                        let mut ctx = Ctx::new(Parts {
                            operation_id: entry.operation_id,
                            path,
                            params: &route.params,
                            query: &query,
                            headers: &headers,
                            body: black_box(&body),
                            actor: &actor,
                            repo: None,
                            git: &git,
                            read_jobs: &read_jobs,
                            access: Access::Read(tx),
                            clock: clock.as_ref(),
                            urls: &urls,
                        });
                        (entry.handler)(&mut ctx)
                    })
                    .unwrap_or_else(|e| panic!("{e}"))
            });
        });
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);
