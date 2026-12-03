//! End-to-end benchmarks: decode + line index, diff, alignment.
//!
//! Inputs are synthetic source-like files with ~1% of lines edited (changed, inserted or
//! deleted) at scattered positions.

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use fastdiff_core::{Alignment, DiffOptions, TextFile, WhitespaceMode, diff_texts, inline_diff};

/// xorshift64* PRNG, deterministic.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn line(i: u64, salt: u64) -> String {
    match i % 7 {
        0 => format!("fn function_{i}(arg: u32) -> u32 {{\n"),
        1 => format!(
            "    let value_{i} = compute({}, \"text {salt}\");\n",
            i % 97
        ),
        2 => "\n".to_string(),
        3 => format!("    if value_{i} > {} {{ return value_{i}; }}\n", i % 13),
        4 => "    }\n".to_string(),
        5 => format!("    // comment number {i} with some words in it\n"),
        _ => "}\n".to_string(),
    }
}

/// Two files of `n` lines; the second has ~1% of lines changed, inserted or deleted.
fn make_pair(n: u64) -> (Vec<u8>, Vec<u8>) {
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    let mut a = String::with_capacity(n as usize * 40);
    let mut b = String::with_capacity(n as usize * 40);
    for i in 0..n {
        let l = line(i, 0);
        a.push_str(&l);
        match rng.next() % 300 {
            0 => b.push_str(&line(i, 1)), // changed
            1 => {}                       // deleted
            2 => {
                b.push_str(&l);
                b.push_str(&format!("    inserted_line({i});\n")); // inserted
            }
            _ => b.push_str(&l),
        }
    }
    (a.into_bytes(), b.into_bytes())
}

fn pipeline(c: &mut Criterion) {
    for (name, n) in [("100k", 100_000), ("1M", 1_000_000)] {
        let (a, b) = make_pair(n);
        let mut group = c.benchmark_group(format!("pipeline_{name}"));
        group.sample_size(if n > 100_000 { 10 } else { 30 });

        group.bench_function("load+diff+align", |bench| {
            bench.iter_batched(
                || (a.clone(), b.clone()),
                |(a, b)| {
                    let ta = TextFile::from_bytes(a);
                    let tb = TextFile::from_bytes(b);
                    let d = diff_texts(&ta, &tb, &DiffOptions::default());
                    let al = Alignment::two_way(&d, Some(3));
                    black_box((d.stats, al.rows.len()))
                },
                BatchSize::LargeInput,
            )
        });

        let ta = TextFile::from_bytes(a.clone());
        let tb = TextFile::from_bytes(b.clone());
        group.bench_function("load", |bench| {
            bench.iter_batched(
                || a.clone(),
                |a| black_box(TextFile::from_bytes(a).line_count()),
                BatchSize::LargeInput,
            )
        });
        group.bench_function("diff", |bench| {
            bench.iter(|| black_box(diff_texts(&ta, &tb, &DiffOptions::default()).stats))
        });
        let ws = DiffOptions {
            whitespace: WhitespaceMode::Change,
            ignore_eol: true,
            ..DiffOptions::default()
        };
        group.bench_function("diff_ignore_ws", |bench| {
            bench.iter(|| black_box(diff_texts(&ta, &tb, &ws).stats))
        });
        let d = diff_texts(&ta, &tb, &DiffOptions::default());
        group.bench_function("align_unfolded", |bench| {
            bench.iter(|| black_box(Alignment::two_way(&d, None).rows.len()))
        });
        group.bench_function("align_folded", |bench| {
            bench.iter(|| black_box(Alignment::two_way(&d, Some(3)).rows.len()))
        });
        group.finish();
    }
}

fn inline(c: &mut Criterion) {
    let a = "    let value_12345 = compute(42, \"some text here\", other_argument, 3.14);";
    let b = "    let value_12346 = compute(43, \"some text there\", other_argument, 2.71);";
    c.bench_function("inline_diff_line", |bench| {
        bench.iter(|| black_box(inline_diff(black_box(a), black_box(b), 10_000)))
    });
}

criterion_group!(benches, pipeline, inline);
criterion_main!(benches);
