use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use hubdouble_api_repos::release_short_description;
use hubdouble_model::{glob, ref_matches};
use serde_json::json;

fn branch_rule_matching(c: &mut Criterion) {
    c.bench_function("ruleset glob on a nested branch", |b| {
        b.iter(|| {
            black_box(glob(
                black_box("refs/heads/releases/**/*"),
                black_box("refs/heads/releases/v5/v5.1/hotfix"),
            ))
        });
    });
    let stars = format!("{}c*b", "a*".repeat(15));
    let deep = format!("{}c/*b", "**/".repeat(7));
    let long_ref = format!("{}b", "a".repeat(254));
    let long_path = format!("{}ab", "a/".repeat(126));
    c.bench_function("ruleset glob that backtracks on stars and fails", |b| {
        b.iter(|| {
            black_box(glob(black_box(&stars), black_box(&long_ref)))
                || black_box(glob(black_box(&deep), black_box(&long_path)))
        });
    });
    let conditions = json!({"ref_name": {
        "include": ["~DEFAULT_BRANCH", "refs/heads/release/*", "refs/heads/prompts/**"],
        "exclude": ["refs/heads/release/old-*"],
    }});
    c.bench_function("ruleset ref_name condition", |b| {
        b.iter(|| {
            black_box(ref_matches(
                Some(black_box(&conditions)),
                black_box("prompts/proposal-1"),
                "main",
            ))
        });
    });
}

fn release_short_descriptions(c: &mut Criterion) {
    let changelog = format!(
        "## What's Changed\n{}\n\n```rust\nfn main() {{}}\n```\n\n\
         [![ci](https://img.shields.io/badge/ci-passing-green)](https://ci.test)\n\n\
         | a | b |\n|---|---|\n| 1 | 2 |\n\n\
         **Full Changelog**: https://github.com/acme/public/compare/v1.0.0...v1.1.0",
        (1..=40)
            .map(|n| format!(
                "* fix the parser by @alice in https://github.com/acme/public/pull/{n}"
            ))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let ampersands = format!("<a title=\"{}\">x</a>", "&".repeat(125_000));
    for (name, body) in [
        ("release short description of a changelog", changelog),
        (
            "release short description of 125,000 ampersands in an attribute",
            ampersands,
        ),
    ] {
        c.bench_function(name, |b| {
            b.iter(|| {
                black_box(release_short_description(
                    black_box(&body),
                    "https://github.com",
                    "acme",
                    "public",
                    "v1.1.0",
                ))
            });
        });
    }
}

criterion_group!(benches, branch_rule_matching, release_short_descriptions);
criterion_main!(benches);
