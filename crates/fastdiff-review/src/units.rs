//! Changed lines and review units of a file, with their reading cost and stable identity.

use std::collections::HashMap;
use std::hash::Hasher;

use fastdiff_core::ChunkKind;
use xxhash_rust::xxh3::Xxh3;

use crate::text::{self, normalize, token_cost, tokens};
use crate::{Analysis, ChangedLine, FileInput, FileReview, Item, Noise, Side, Unit};

/// Analyze a whole comparison: units per file, then the cross-file passes (noise, findings,
/// groups).
pub fn analyze(files: &[FileInput]) -> Analysis {
    let mut a = Analysis { files: files.iter().map(analyze_file).collect(), ..Default::default() };
    crate::noise::apply(files, &mut a);
    a.findings = crate::smells::find(files, &a);
    a.groups = crate::order::groups_with(&a, &crate::order::unit_flags(files, &a));
    a
}

/// The innermost items enclosing `line`, outermost first.
fn enclosing(items: &[Item], line: u32) -> Vec<&Item> {
    let mut v: Vec<&Item> = items.iter().filter(|i| i.lines.start <= line && line < i.lines.end).collect();
    // Outer items first: longer ranges, then earlier starts.
    v.sort_by_key(|i| (i.lines.start, std::cmp::Reverse(i.lines.end)));
    v
}

fn symbol_path(items: &[Item], line: u32) -> String {
    enclosing(items, line).iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(" › ")
}

/// Is this a test path or test symbol?
pub fn is_test(path: &str, symbol: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let file = p.rsplit('/').next().unwrap_or(&p);
    p.contains("/tests/")
        || p.starts_with("tests/")
        || p.contains("/test/")
        || p.starts_with("test/")
        || p.contains("__tests__")
        || file.starts_with("test_")
        || file.contains("_test.")
        || file.contains(".test.")
        || file.contains(".spec.")
        || file.contains("_spec.")
        || symbol.split(" › ").any(|s| s == "tests" || s == "test" || s.starts_with("test_") || s.starts_with("Test"))
}

/// One file: changed lines, units, costs and identities.
pub fn analyze_file(f: &FileInput) -> FileReview {
    let texts = [f.old, f.new];
    let line = |side: Side, l: u32| -> &str {
        texts[side.index()].filter(|t| l < t.line_count()).map(|t| t.line(l)).unwrap_or("")
    };
    let mut out = FileReview { path: f.path.to_string(), old_path: f.old_path.map(str::to_string), ..Default::default() };
    // Occurrence counter per (side, symbol, normalized text), for identical lines.
    let mut seen: HashMap<(Side, String, String), u32> = HashMap::new();
    let deleted_file = f.new.is_none_or(|t| t.line_count() == 0) && f.old.is_some_and(|t| t.line_count() > 0);

    for chunk in &f.diff.chunks {
        if chunk.kind == ChunkKind::Equal {
            continue;
        }
        let olds: Vec<u32> = if matches!(chunk.kind, ChunkKind::Delete | ChunkKind::Replace) { chunk.a.clone().collect() } else { vec![] };
        let news: Vec<u32> = if matches!(chunk.kind, ChunkKind::Insert | ChunkKind::Replace) { chunk.b.clone().collect() } else { vec![] };
        // Units of this chunk, keyed by symbol path, in order of appearance (new side first).
        let mut chunk_units: Vec<usize> = Vec::new();
        let unit_for = |out: &mut FileReview, symbol: String, chunk_units: &mut Vec<usize>, new_side: bool| -> usize {
            if let Some(&u) = chunk_units.iter().find(|&&u| out.units[u].symbol == symbol) {
                return u;
            }
            // A new unit starts when the symbol changes along the new side; the old side
            // joins a unit with its symbol, else the chunk's first unit.
            if !new_side && let Some(&u) = chunk_units.first() {
                return u;
            }
            out.units.push(Unit {
                symbol,
                old: 0..0,
                new: 0..0,
                hash: 0,
                lines: Vec::new(),
                cost: 0.0,
                noise: None,
                defines: Vec::new(),
                uses: Vec::new(),
                test: false,
            });
            chunk_units.push(out.units.len() - 1);
            out.units.len() - 1
        };
        // Cost of replace pairs: only the changed tokens plus a small base.
        let pair_cost = |o: &str, n: &str| -> (f32, f32) {
            let (a, b) = (tokens(o), tokens(n));
            let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
            let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
            let (ca, cb) = (a.len() - pre - suf, b.len() - pre - suf);
            let full = (token_cost(a.len()), token_cost(b.len()));
            ((0.15 + ca as f32 / 7.0).min(full.0), (0.15 + cb as f32 / 7.0).min(full.1))
        };
        let mut push = |out: &mut FileReview, side: Side, l: u32, cost: f32, u: usize| {
            let items = f.items[side.index()];
            let symbol = symbol_path(items, l);
            let norm = normalize(line(side, l));
            let k = seen.entry((side, symbol.clone(), norm.clone())).or_insert(0);
            let mut h = Xxh3::new();
            for part in [out.path.as_bytes(), &[side as u8], symbol.as_bytes(), norm.as_bytes()] {
                h.write(part);
                h.write(&[0]);
            }
            h.write(&k.to_le_bytes());
            *k += 1;
            let idx = out.lines.len() as u32;
            out.lines.push(ChangedLine { side, line: l, hash: h.finish(), cost, unit: u as u32 });
            let unit = &mut out.units[u];
            unit.lines.push(idx);
            unit.cost += cost;
            let r = if side == Side::Old { &mut unit.old } else { &mut unit.new };
            if r.start == r.end {
                *r = l..l + 1;
            } else {
                r.start = r.start.min(l);
                r.end = r.end.max(l + 1);
            }
        };
        let paired = olds.len().min(news.len());
        for (i, &l) in news.iter().enumerate() {
            let u = unit_for(&mut out, symbol_path(f.items[1], l), &mut chunk_units, true);
            let cost = if i < paired { pair_cost(line(Side::Old, olds[i]), line(Side::New, l)).1 } else { text::line_cost(line(Side::New, l)) };
            push(&mut out, Side::New, l, cost, u);
        }
        for (i, &l) in olds.iter().enumerate() {
            let u = unit_for(&mut out, symbol_path(f.items[0], l), &mut chunk_units, false);
            let cost = if i < paired { pair_cost(line(Side::Old, l), line(Side::New, news[i])).0 } else { text::line_cost(line(Side::Old, l)) };
            push(&mut out, Side::Old, l, cost, u);
        }
    }

    // Whole deletions are one decision, not a page of reading: the header and signature cost,
    // the body almost nothing.
    if deleted_file {
        for (i, l) in out.lines.iter_mut().enumerate() {
            l.cost = if i == 0 { 1.0 } else { 0.01 };
        }
        for u in &mut out.units {
            u.noise = Some(Noise::DeletedFile);
        }
    } else {
        let new_names: std::collections::HashSet<&str> = f.items[1].iter().map(|i| i.name.as_str()).collect();
        for item in f.items[0].iter().filter(|i| !new_names.contains(i.name.as_str())) {
            let ids: Vec<usize> = (0..out.lines.len())
                .filter(|&i| out.lines[i].side == Side::Old && item.lines.contains(&out.lines[i].line))
                .collect();
            if ids.len() as u32 == item.lines.len() as u32 && ids.len() > 2 {
                for &i in &ids {
                    if out.lines[i].line != item.lines.start {
                        out.lines[i].cost = 0.02;
                    }
                }
                let units: std::collections::BTreeSet<u32> = ids.iter().map(|&i| out.lines[i].unit).collect();
                for u in units {
                    let unit = &out.units[u as usize];
                    if unit.lines.iter().all(|&i| ids.contains(&(i as usize))) {
                        out.units[u as usize].noise = Some(Noise::DeletedItem);
                    }
                }
            }
        }
    }

    // Unit totals, identity, what they define and use.
    for u in 0..out.units.len() {
        let mut h = Xxh3::new();
        h.write(out.path.as_bytes());
        h.write(out.units[u].symbol.as_bytes());
        let mut cost = 0.0;
        let mut uses: Vec<String> = Vec::new();
        for &i in &out.units[u].lines {
            let l = &out.lines[i as usize];
            h.write(&l.hash.to_le_bytes());
            cost += l.cost;
            for id in text::identifiers(line(l.side, l.line)) {
                if !uses.iter().any(|x| x == id) {
                    uses.push(id.to_string());
                }
            }
        }
        let unit = &out.units[u];
        let mut defines: Vec<String> = Vec::new();
        for (side, r) in [(0, &unit.old), (1, &unit.new)] {
            for item in f.items[side] {
                if r.contains(&item.lines.start) && !defines.contains(&item.name) {
                    defines.push(item.name.clone());
                }
            }
        }
        // A unit inside a function whose body changed also changes that function.
        if defines.is_empty()
            && let Some(last) = unit.symbol.rsplit(" › ").next().filter(|s| !s.is_empty())
        {
            defines.push(last.to_string());
        }
        uses.retain(|u| !defines.contains(u));
        let test = is_test(&out.path, &unit.symbol);
        let unit = &mut out.units[u];
        unit.hash = h.finish();
        unit.cost = cost;
        unit.uses = uses;
        unit.defines = defines;
        unit.test = test;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastdiff_core::{DiffOptions, TextFile, diff_texts};

    pub(crate) fn file(path: &str, a: &str, b: &str, items: [&[Item]; 2]) -> FileReview {
        let (ta, tb) = (TextFile::from_string(a.into()), TextFile::from_string(b.into()));
        let d = diff_texts(&ta, &tb, &DiffOptions::default());
        analyze_file(&FileInput { path, old_path: None, old: Some(&ta), new: Some(&tb), diff: &d, items, lang: Some("rust") })
    }

    fn item(name: &str, lines: std::ops::Range<u32>) -> Item {
        Item { name: name.into(), kind: "function".into(), lines }
    }

    #[test]
    fn units_split_at_items_and_lines_keep_their_identity() {
        let a = "fn a() {\n    1\n}\nfn b() {\n    2\n}\n";
        let b = "fn a() {\n    one\n}\nfn b() {\n    two\n}\n";
        let items = [item("a", 0..3), item("b", 3..6)];
        let r = file("x.rs", a, b, [&items, &items]);
        assert_eq!(r.units.len(), 2, "{:#?}", r.units);
        assert_eq!(r.units[0].symbol, "a");
        assert_eq!(r.units[1].symbol, "b");
        assert_eq!(r.lines.len(), 4, "two removed, two added");
        // An edit elsewhere doesn't change the identity of b's lines.
        let b2 = "// header\nfn a() {\n    one\n}\nfn b() {\n    two\n}\n";
        let items2 = [item("a", 1..4), item("b", 4..7)];
        let r2 = file("x.rs", a, b2, [&items, &items2]);
        let h = |r: &FileReview, s: &str| r.lines.iter().find(|l| l.side == Side::New && r.units[l.unit as usize].symbol == s).map(|l| l.hash);
        assert_eq!(h(&r, "b"), h(&r2, "b"));
    }

    #[test]
    fn replace_costs_the_changed_tokens() {
        let r = file("x.rs", "let total = compute(a, b, c, d, e);\n", "let total = compute(a, b, c, d, f);\n", [&[], &[]]);
        let full = text::line_cost("let total = compute(a, b, c, d, f);");
        assert!(r.lines.iter().all(|l| l.cost < full), "{:?}", r.lines);
    }

    #[test]
    fn deleted_items_cost_their_signature() {
        let a = "fn keep() {}\nfn gone() {\n    a();\n    b();\n    c();\n}\n";
        let b = "fn keep() {}\n";
        let r = file("x.rs", a, b, [&[item("keep", 0..1), item("gone", 1..6)], &[item("keep", 0..1)]]);
        assert!(r.cost() < 2.0, "{}", r.cost());
        assert_eq!(r.units[0].noise, Some(Noise::DeletedItem));
    }

    #[test]
    fn tests_are_recognised() {
        assert!(is_test("src/tests/a.rs", ""));
        assert!(is_test("foo_test.go", ""));
        assert!(is_test("src/lib.rs", "tests › parses"));
        assert!(!is_test("src/lib.rs", "parse"));
    }
}
