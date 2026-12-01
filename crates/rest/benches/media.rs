use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use hubdouble_rest::{GithubMedia, Vnd, media_type, ranked, unsupported_ranges};

fn distinct_qualities(kind: &str, count: usize) -> String {
    (0..count)
        .map(|i| format!("{kind}{i};q=0.{:05}", count - i))
        .collect::<Vec<_>>()
        .join(", ")
}

fn read(accept: &str) -> usize {
    GithubMedia::of(accept, Vnd::Lower).map_or(0, |github| github.params().count())
}

fn bench(c: &mut Criterion) {
    let mut group = c.benchmark_group("media");
    for (name, accept) in [
        (
            "a_github_header_with_a_param",
            "application/vnd.github.v3.raw+json".to_owned(),
        ),
        (
            "a_browser_header",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_owned(),
        ),
    ] {
        group.bench_function(format!("read_{name}"), |b| {
            b.iter(|| read(black_box(&accept)));
        });
        group.bench_function(format!("media_type_of_{name}"), |b| {
            b.iter(|| media_type(black_box(Some(&accept)), "v3", Vnd::Lower));
        });
    }
    let many = distinct_qualities("application/vnd.github.n", 2000);
    group.bench_function("rank_2000_github_ranges_of_distinct_quality", |b| {
        b.iter(|| ranked(black_box(&many)).count());
    });
    group.bench_function("read_2000_github_ranges_of_distinct_quality", |b| {
        b.iter(|| read(black_box(&many)));
    });
    let wide = distinct_qualities("application/vnd.github.n", 40000);
    group.bench_function(
        "media_type_of_40000_github_ranges_of_distinct_quality",
        |b| {
            b.iter(|| media_type(black_box(Some(&wide)), "v3", Vnd::Lower));
        },
    );
    let refused = distinct_qualities("text/x", 40000);
    group.bench_function("refuse_40000_ranges_of_distinct_quality", |b| {
        b.iter(|| {
            unsupported_ranges(black_box(&refused), &[], Vnd::Lower).map(|names| names.len())
        });
    });
    let names = format!(
        "application/vnd.github.{}+json",
        (0..40000)
            .map(|i| format!("n{i}"))
            .collect::<Vec<_>>()
            .join(".")
    );
    group.bench_function("media_type_of_one_github_range_with_40000_names", |b| {
        b.iter(|| media_type(black_box(Some(&names)), "v3", Vnd::Lower));
    });
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
