use std::fmt::Write as _;
use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use hubdouble_api_gitdata::{branch_order, codeowners, decode_base64, wrapped_base64};

fn file_contents(c: &mut Criterion) {
    let data: Vec<u8> = (0..64 * 1024)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    let encoded = wrapped_base64(&data);
    let mut group = c.benchmark_group("contents");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_function("encode a 64 KiB file", |b| {
        b.iter(|| wrapped_base64(black_box(&data)));
    });
    group.bench_function("decode a 64 KiB blob", |b| {
        b.iter(|| decode_base64(black_box(&encoded)));
    });
    group.finish();
}

fn codeowners_rules(c: &mut Criterion) {
    let text = (1..=20_000).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "/shared/area-{n}/ @alice");
        text
    });
    let mut group = c.benchmark_group("codeowners");
    group.throughput(Throughput::Bytes(text.len() as u64));
    group.bench_function("read the rules of a 20000-rule file", |b| {
        b.iter(|| codeowners::spans(black_box(&text)).count());
    });
    group.finish();
}

fn tag_signatures(c: &mut Criterion) {
    let mut message = (1..=1_000).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "- change {n} of the release notes, one line each");
        text
    });
    let unsigned = message.clone();
    message.push_str(
        "-----BEGIN PGP SIGNATURE-----\n\niQIzBAABCAAd\n=Mj7Z\n-----END PGP SIGNATURE-----\n",
    );
    let mut group = c.benchmark_group("tags");
    group.throughput(Throughput::Bytes(message.len() as u64));
    group.bench_function("find the signature of a signed tag message", |b| {
        b.iter(|| hubdouble_api_gitdata::signature_start(black_box(&message)));
    });
    group.bench_function("find no signature in an unsigned tag message", |b| {
        b.iter(|| hubdouble_api_gitdata::signature_start(black_box(&unsigned)));
    });
    group.finish();
}

fn branch_list_order(c: &mut Criterion) {
    let names: Vec<String> = (1..=5_000)
        .map(|n| format!("refs/heads/{}-fix-issue-{n}/part-{}", n % 97, n % 13))
        .collect();
    let mut group = c.benchmark_group("branches");
    group.throughput(Throughput::Elements(names.len() as u64));
    group.bench_function("sort 5000 branch names in list order", |b| {
        b.iter(|| {
            let mut sorted: Vec<&str> = black_box(&names).iter().map(String::as_str).collect();
            sorted.sort_by(|a, b| branch_order(a, b));
            sorted
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    file_contents,
    codeowners_rules,
    tag_signatures,
    branch_list_order
);
criterion_main!(benches);
