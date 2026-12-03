use std::collections::BTreeMap;
use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use hubdouble_ext::{ExtLog, ExtState, ExtStore, FaultQuery, FaultSpec, FaultTable, Query};
use hubdouble_model::Timestamp;

#[derive(Clone, Default)]
struct BenchState {
    counter: i64,
}

impl ExtState for BenchState {
    fn restore_from(&mut self, seeded: &Self) {
        *self = seeded.clone();
    }
}

fn ext_hot_paths(c: &mut Criterion) {
    let empty_faults = FaultTable::new();
    let parsed_query = Query::parse("filter_code_repo_id=42&page=0&per_page=100");
    let fq = FaultQuery {
        method: "GET",
        path: "/api/public/v1/open-issue-groups",
        operation: "aikido/issue_groups/open",
        query: &parsed_query,
    };
    c.bench_function("ext fault lookup without faults", |b| {
        b.iter(|| black_box(empty_faults.take(black_box(&fq))));
    });

    let active_faults = FaultTable::new();
    active_faults
        .add(FaultSpec {
            method: Some("GET".to_owned()),
            path: Some("/api/public/v1/issues/*".to_owned()),
            operation: None,
            query: BTreeMap::from([("page".to_owned(), "9".to_owned())]),
            status: Some(503),
            body: None,
            body_fill_bytes: None,
            headers: BTreeMap::new(),
            delay_ms: 0,
            truncate_bytes: None,
            abort_after_bytes: None,
            count: None,
        })
        .unwrap_or_else(|e| panic!("add fault: {e}"));
    c.bench_function("ext fault lookup with non-matching glob rule", |b| {
        b.iter(|| black_box(active_faults.take(black_box(&fq))));
    });

    let log = ExtLog::default();
    c.bench_function("ext log record", |b| {
        b.iter(|| {
            log.record(
                Timestamp::SEED,
                black_box("GET"),
                black_box("/api/public/v1/open-issue-groups"),
                black_box(Some("filter_code_repo_id=42&page=0&per_page=100")),
                black_box("aikido/issue_groups/open"),
                black_box(Some("bench-client")),
                200,
                None,
            );
        });
    });

    c.bench_function("ext query parse", |b| {
        b.iter(|| {
            black_box(Query::parse(black_box(
                "filter_code_repo_id=42&page=0&per_page=100&filter_name=local-e2e",
            )))
        });
    });

    let store = ExtStore::new(BenchState::default());
    c.bench_function("ext store view", |b| {
        b.iter(|| {
            store
                .view(|s| Ok::<_, ()>(black_box(s.counter)))
                .unwrap_or_else(|()| panic!("view failed"))
        });
    });
    c.bench_function("ext store update_in_place", |b| {
        b.iter(|| {
            store.update_in_place(|s| {
                s.counter = s.counter.wrapping_add(1);
                black_box(s.counter)
            })
        });
    });
}

criterion_group!(benches, ext_hot_paths);
criterion_main!(benches);
