use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use hubdouble_api_meta::license_key;

const MIT: &str = include_str!("../data/licenses/mit.txt");
const GPL: &str = include_str!("../data/licenses/gpl-3.0.txt");

fn bench(c: &mut Criterion) {
    let other = "A text of our own terms, which is no known license. ".repeat(600);
    let mut group = c.benchmark_group("license_of_a_file");
    for (name, text) in [
        ("the_mit_text", MIT),
        ("the_gpl_3_text", GPL),
        ("another_text_of_32_kib", other.as_str()),
    ] {
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_function(name, |b| b.iter(|| license_key(black_box(text))));
    }
    group.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
