//! Reading orders and groups: a def-use graph between the changed units of a comparison, its
//! connected components as groups, the selectable reading orders and a risk score per unit.
//!
//! Unit A *uses* unit B when A mentions a name that B defines or changes (exact names, different
//! units). Callees come before their users in the dependency order; cycles keep tree order.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use serde::{Deserialize, Serialize};

use crate::text::{self, Tok};
use crate::{Analysis, FileInput, Noise, Severity, Side, Unit};

/// A unit of the comparison: (file index, unit index).
pub type UnitRef = (u32, u32);

/// Title of the noise group.
pub const NOISE_TITLE: &str = "Noise: formatting, renames, moves, imports";

/// A group of units that belong together: (file index, unit index) pairs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub title: String,
    pub units: Vec<(u32, u32)>,
    /// Imports, formatting, renames only.
    pub noise: bool,
    /// Why each unit is here, one per unit: empty for the first unit of a def-use group, the kind
    /// of noise in the noise group.
    #[serde(default)]
    pub why: Vec<String>,
}

/// Facts about a unit that need the texts, which `Analysis` doesn't keep (see [`unit_flags`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitFlags {
    /// Only import, `use`, `#include` or `require` lines changed (blank and comment lines aside).
    pub import_only: bool,
    /// A changed definition line is public: starts with `pub`, `export` or `public`, or defines
    /// an exported (capitalized) Go name.
    pub public_api: bool,
}

/// A reading order for the file list and "next change".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// Files as listed, units by line.
    #[default]
    Tree,
    /// Definitions before the units that use them.
    Dependencies,
    /// Def-use groups, noise last.
    Groups,
    /// The agent's chapters, with what no chapter covers first.
    Chapters,
    /// Tests right before the code they test.
    TestsFirst,
    /// Tests right after the code they test.
    TestsLast,
    /// Highest risk first.
    Risk,
}

impl Order {
    pub const ALL: [Order; 7] =
        [Order::Tree, Order::Dependencies, Order::Groups, Order::Chapters, Order::TestsFirst, Order::TestsLast, Order::Risk];

    pub fn label(self) -> &'static str {
        match self {
            Order::Tree => "Tree",
            Order::Dependencies => "Dependencies",
            Order::Groups => "Groups",
            Order::Chapters => "Agent chapters",
            Order::TestsFirst => "Tests first",
            Order::TestsLast => "Tests last",
            Order::Risk => "Risk first",
        }
    }
}

/// All units in tree order: files as in `a.files`, units by line (the order `analyze_file`
/// creates them in, which follows the diff chunks).
pub fn tree(a: &Analysis) -> Vec<UnitRef> {
    a.files.iter().enumerate().flat_map(|(f, fr)| (0..fr.units.len()).map(move |u| (f as u32, u as u32))).collect()
}

fn unit(a: &Analysis, r: UnitRef) -> &Unit {
    &a.files[r.0 as usize].units[r.1 as usize]
}

fn flag(flags: &[Vec<UnitFlags>], r: UnitRef) -> UnitFlags {
    flags.get(r.0 as usize).and_then(|v| v.get(r.1 as usize)).copied().unwrap_or_default()
}

/// The last path component.
fn file_name(a: &Analysis, f: u32) -> &str {
    let p = &a.files[f as usize].path;
    p.rsplit('/').next().unwrap_or(p)
}

/// The def-use graph over all units. Node ids are positions in tree order.
struct Graph<'a> {
    nodes: Vec<UnitRef>,
    /// `uses[a]`: (b, name) when unit a uses `name`, which unit b defines; one entry per b.
    uses: Vec<Vec<(usize, &'a str)>>,
    /// The reverse: `used_by[b]`: (a, name).
    used_by: Vec<Vec<(usize, &'a str)>>,
}

impl<'a> Graph<'a> {
    /// Built through a name → defining units index, not by comparing all pairs.
    fn new(a: &'a Analysis) -> Self {
        let nodes = tree(a);
        let mut defs: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, &r) in nodes.iter().enumerate() {
            for d in &unit(a, r).defines {
                defs.entry(d.as_str()).or_default().push(i);
            }
        }
        let mut stamp = vec![usize::MAX; nodes.len()];
        let mut uses = vec![Vec::new(); nodes.len()];
        let mut used_by = vec![Vec::new(); nodes.len()];
        for (i, &r) in nodes.iter().enumerate() {
            for name in &unit(a, r).uses {
                for &b in defs.get(name.as_str()).into_iter().flatten() {
                    if b != i && stamp[b] != i {
                        stamp[b] = i;
                        uses[i].push((b, name.as_str()));
                        used_by[b].push((i, name.as_str()));
                    }
                }
            }
        }
        Graph { nodes, uses, used_by }
    }
}

/// Strongly connected components of `adj`: a component id per node.
fn sccs(adj: &[Vec<usize>]) -> Vec<usize> {
    let n = adj.len();
    let (mut index, mut low, mut on) = (vec![usize::MAX; n], vec![0; n], vec![false; n]);
    let (mut comp, mut stack, mut next, mut count) = (vec![usize::MAX; n], Vec::new(), 0, 0);
    for s in 0..n {
        if index[s] != usize::MAX {
            continue;
        }
        // Iterative Tarjan: (node, next edge) frames instead of recursion.
        let mut call = vec![(s, 0)];
        index[s] = next;
        low[s] = next;
        next += 1;
        stack.push(s);
        on[s] = true;
        while let Some(&(v, e)) = call.last() {
            if e < adj[v].len() {
                call.last_mut().unwrap().1 += 1;
                let w = adj[v][e];
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    call.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                call.pop();
                if let Some(&(p, _)) = call.last() {
                    low[p] = low[p].min(low[v]);
                }
                if low[v] == index[v] {
                    while let Some(w) = stack.pop() {
                        on[w] = false;
                        comp[w] = count;
                        if w == v {
                            break;
                        }
                    }
                    count += 1;
                }
            }
        }
    }
    comp
}

/// `nodes` (ascending graph ids, i.e. tree order) sorted so that definitions come before the
/// units that use them. A cycle is read as one block in tree order; among the blocks that are
/// ready, the earliest in tree order goes first, so unconnected units keep their place.
fn dep_sort(g: &Graph, nodes: &[usize]) -> Vec<usize> {
    let local: HashMap<usize, usize> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let adj: Vec<Vec<usize>> =
        nodes.iter().map(|&n| g.uses[n].iter().filter_map(|(b, _)| local.get(b).copied()).collect()).collect();
    let comp = sccs(&adj);
    let nc = comp.iter().max().map_or(0, |m| m + 1);
    let mut members = vec![Vec::new(); nc];
    for (i, &c) in comp.iter().enumerate() {
        members[c].push(i);
    }
    // A component waits for the components it uses.
    let mut waiting = vec![0usize; nc];
    let mut users = vec![Vec::new(); nc];
    for (i, out) in adj.iter().enumerate() {
        for &b in out {
            if comp[i] != comp[b] {
                users[comp[b]].push(comp[i]);
                waiting[comp[i]] += 1;
            }
        }
    }
    let mut ready: BinaryHeap<Reverse<(usize, usize)>> =
        (0..nc).filter(|&c| waiting[c] == 0).map(|c| Reverse((members[c][0], c))).collect();
    let mut out = Vec::with_capacity(nodes.len());
    while let Some(Reverse((_, c))) = ready.pop() {
        out.extend(members[c].iter().map(|&i| nodes[i]));
        for &u in &users[c] {
            waiting[u] -= 1;
            if waiting[u] == 0 {
                ready.push(Reverse((members[u][0], u)));
            }
        }
    }
    out
}

/// Why a unit counts as noise, or `None`.
fn noise_reason(a: &Analysis, flags: &[Vec<UnitFlags>], r: UnitRef) -> Option<String> {
    let u = unit(a, r);
    if let Some(n) = &u.noise {
        return Some(match n {
            Noise::Format => "formatting only".into(),
            Noise::Comment => "comments only".into(),
            Noise::Generated => "generated file".into(),
            Noise::Moved { path, line } => format!("moved, other end in {path}:{}", line + 1),
            Noise::Rename { from, to } => format!("renames `{from}` → `{to}`"),
            Noise::Systematic { group } => format!("the same edit as elsewhere (pattern {group})"),
            Noise::DeletedFile => "file deleted".into(),
            Noise::DeletedItem => "item deleted".into(),
        });
    }
    if a.files[r.0 as usize].generated {
        return Some("generated file".into());
    }
    flag(flags, r).import_only.then(|| "imports only".into())
}

/// Def-use groups without the import check (`Analysis` has no texts); see [`groups_with`].
pub fn groups(a: &Analysis) -> Vec<Group> {
    groups_with(a, &[])
}

/// Def-use groups: the connected components of the graph (ignoring direction) in order of their
/// first unit, each in dependency order with a reason per unit. Noise units (a `noise` kind, a
/// generated file, or `import_only` in `flags`) form one last group.
pub fn groups_with(a: &Analysis, flags: &[Vec<UnitFlags>]) -> Vec<Group> {
    let g = Graph::new(a);
    let n = g.nodes.len();
    let reasons: Vec<Option<String>> = g.nodes.iter().map(|&r| noise_reason(a, flags, r)).collect();
    let noise = |i: usize| reasons[i].is_some();

    // Union-find; the root is the smallest id, so components come out in tree order.
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    // Names that link half the change (`new`, `line`, a field every function reads) say nothing
    // about what belongs together: such edges don't join groups.
    let mut defined: HashMap<&str, usize> = HashMap::new();
    let mut used: HashMap<&str, usize> = HashMap::new();
    for i in 0..n {
        for d in &unit(a, g.nodes[i]).defines {
            *defined.entry(d.as_str()).or_default() += 1;
        }
        for &(_, name) in &g.uses[i] {
            *used.entry(name).or_default() += 1;
        }
    }
    let max_users = (n / 25).max(8);
    let telling = |name: &str| {
        name.chars().count() > 2
            && !GENERIC.contains(&name)
            && defined.get(name).copied().unwrap_or(0) <= 2
            && used.get(name).copied().unwrap_or(0) <= max_users
    };
    for i in (0..n).filter(|&i| !noise(i)) {
        for &(b, name) in &g.uses[i] {
            if !noise(b) && telling(name) {
                let (x, y) = (find(&mut parent, i), find(&mut parent, b));
                parent[x.max(y)] = x.min(y);
            }
        }
    }
    let mut comps: Vec<Vec<usize>> = Vec::new();
    let mut slot: HashMap<usize, usize> = HashMap::new();
    for i in (0..n).filter(|&i| !noise(i)) {
        let root = find(&mut parent, i);
        let k = *slot.entry(root).or_insert_with(|| {
            comps.push(Vec::new());
            comps.len() - 1
        });
        comps[k].push(i);
    }

    // A group much larger than one sitting tells nothing either: its units go back to their
    // files. Units that joined nothing: one group per file, so the list stays short.
    let comps: Vec<Vec<usize>> = comps
        .into_iter()
        .flat_map(|c| if c.len() > MAX_GROUP { c.into_iter().map(|i| vec![i]).collect() } else { vec![c] })
        .collect();
    let mut singles: HashMap<u32, usize> = HashMap::new();
    let mut merged: Vec<Vec<usize>> = Vec::new();
    for c in comps {
        if c.len() == 1 {
            let f = g.nodes[c[0]].0;
            match singles.get(&f) {
                Some(&k) => merged[k].push(c[0]),
                None => {
                    singles.insert(f, merged.len());
                    merged.push(c);
                }
            }
        } else {
            merged.push(c);
        }
    }
    let lone: std::collections::HashSet<usize> = singles.values().copied().collect();
    let comps = merged;

    let mut out: Vec<Group> = comps
        .iter()
        .enumerate()
        .map(|(ci, c)| (lone.contains(&ci) && c.len() > 1, c))
        .map(|(by_file, c)| {
            if by_file {
                let f = g.nodes[c[0]].0;
                return Group {
                    title: format!("{}: {} changes", short_path(a, f), c.len()),
                    units: c.iter().map(|&i| g.nodes[i]).collect(),
                    noise: false,
                    why: c.iter().map(|&i| unit(a, g.nodes[i]).symbol.clone()).collect(),
                };
            }
            let order = dep_sort(&g, c);
            let pos: HashMap<usize, usize> = order.iter().enumerate().map(|(k, &i)| (i, k)).collect();
            let why = (0..order.len()).map(|k| if k == 0 { String::new() } else { why(a, &g, &pos, order[k], k) }).collect();
            Group { title: title(a, &g, &order), units: order.iter().map(|&i| g.nodes[i]).collect(), noise: false, why }
        })
        .collect();
    let rest: Vec<usize> = (0..n).filter(|&i| noise(i)).collect();
    if !rest.is_empty() {
        out.push(Group {
            title: NOISE_TITLE.into(),
            units: rest.iter().map(|&i| g.nodes[i]).collect(),
            noise: true,
            why: rest.iter().map(|&i| reasons[i].clone().unwrap_or_default()).collect(),
        });
    }
    out
}

/// More units than this in one def-use group: split by file.
const MAX_GROUP: usize = 40;

/// The file name, with its parent folders when another file of the change has the same name.
fn short_path(a: &Analysis, f: u32) -> String {
    let path = &a.files[f as usize].path;
    let parts: Vec<&str> = path.split('/').collect();
    for k in 1..=parts.len() {
        let tail = parts[parts.len() - k..].join("/");
        let clash = a.files.iter().enumerate().any(|(i, o)| i != f as usize && (o.path == tail || o.path.ends_with(&format!("/{tail}"))));
        if !clash {
            return tail;
        }
    }
    path.clone()
}

/// Names too common to tie units together.
pub const GENERIC: &[&str] = &[
    "new", "default", "from", "into", "fmt", "len", "get", "set", "clone", "next", "iter", "map", "run", "init",
    "main", "test", "self", "Self", "None", "Some", "Ok", "Err", "value", "data", "name", "path", "line", "text",
    "index", "items", "item", "key", "id", "kind", "result", "error", "args", "opts", "options", "config", "state",
];

/// "`parse_args` and 3 more" after the defined name most units use; `file › symbol` for one unit.
fn title(a: &Analysis, g: &Graph, order: &[usize]) -> String {
    if let [i] = order {
        let r = g.nodes[*i];
        let sym = &unit(a, r).symbol;
        return if sym.is_empty() { short_path(a, r.0) } else { format!("{} › {sym}", short_path(a, r.0)) };
    }
    let mut best: Option<(&str, usize)> = None;
    for &i in order {
        for d in &unit(a, g.nodes[i]).defines {
            let c = g.used_by[i].iter().filter(|(_, n)| n == d).count();
            if best.is_none_or(|(_, bc)| c > bc) {
                best = Some((d, c));
            }
        }
    }
    let more = order.len() - 1;
    match best {
        Some((name, _)) => format!("`{name}` and {more} more"),
        None => format!("{} and {more} more", file_name(a, g.nodes[order[0]].0)),
    }
}

/// Why unit `i` (at `k` in its group) belongs there: a link to an earlier unit if there is one,
/// else to a later one.
fn why(a: &Analysis, g: &Graph, pos: &HashMap<usize, usize>, i: usize, k: usize) -> String {
    let place = |j: usize| {
        let r = g.nodes[j];
        match unit(a, r).symbol.rsplit(" › ").next().filter(|s| !s.is_empty()) {
            Some(s) => format!("by `{s}` in {}", file_name(a, r.0)),
            None => format!("in {}", file_name(a, r.0)),
        }
    };
    for earlier in [true, false] {
        let side = |j: &usize| pos.get(j).is_some_and(|&p| (p < k) == earlier);
        if let Some(&(j, name)) = g.uses[i].iter().find(|(j, _)| side(j)) {
            return format!("uses `{name}` (changed in {})", file_name(a, g.nodes[j].0));
        }
        if let Some(&(j, name)) = g.used_by[i].iter().find(|(j, _)| side(j)) {
            return format!("defines `{name}`, used {}", place(j));
        }
    }
    String::new()
}

/// Every unit exactly once, in `order`.
///
/// `chapters` are the agent's chapters as unit lists, `risk` the scores of [`risk`] (both may be
/// empty when the order doesn't need them). [`Order::Chapters`] puts the units no chapter covers
/// first, in tree order, as an "unexplained" block, so chapters can't hide code; then the
/// chapters in order, a unit in several chapters only the first time. Unknown or repeated units
/// in the input are dropped, missing ones appended in tree order.
pub fn order(a: &Analysis, order: Order, chapters: &[Vec<(u32, u32)>], risk: &[Vec<f32>]) -> Vec<(u32, u32)> {
    let list = match order {
        Order::Tree => tree(a),
        Order::Dependencies => {
            let g = Graph::new(a);
            let all: Vec<usize> = (0..g.nodes.len()).collect();
            dep_sort(&g, &all).into_iter().map(|i| g.nodes[i]).collect()
        }
        Order::Groups => {
            let mut gs = if a.groups.is_empty() { groups(a) } else { a.groups.clone() };
            gs.sort_by_key(|g| (g.noise, g.units.iter().min().copied()));
            gs.into_iter().flat_map(|g| g.units).collect()
        }
        Order::Chapters => {
            let covered: std::collections::HashSet<UnitRef> = chapters.iter().flatten().copied().collect();
            let mut v: Vec<UnitRef> = tree(a).into_iter().filter(|r| !covered.contains(r)).collect();
            v.extend(chapters.iter().flatten().copied());
            v
        }
        Order::TestsFirst => tests_placed(a, true),
        Order::TestsLast => tests_placed(a, false),
        Order::Risk => {
            let score = |r: &UnitRef| risk.get(r.0 as usize).and_then(|v| v.get(r.1 as usize)).copied().unwrap_or(0.0);
            let mut v = tree(a);
            // Stable: ties keep tree order.
            v.sort_by(|x, y| score(y).total_cmp(&score(x)));
            v
        }
    };
    complete(a, list)
}

/// `list` without unknown and repeated units, plus the missing ones in tree order.
fn complete(a: &Analysis, list: Vec<UnitRef>) -> Vec<UnitRef> {
    let mut seen: Vec<Vec<bool>> = a.files.iter().map(|f| vec![false; f.units.len()]).collect();
    let mut out = Vec::new();
    for r in list.into_iter().chain(tree(a)) {
        if let Some(s) = seen.get_mut(r.0 as usize).and_then(|v| v.get_mut(r.1 as usize))
            && !*s
        {
            *s = true;
            out.push(r);
        }
    }
    out
}

/// Code in tree order with each test unit next to the code it tests: right before the first
/// (`first`) or right after the last (`!first`) non-test unit whose names it uses. That way a
/// test of two units is read before both or after both. Tests that use nothing changed go first
/// or last.
fn tests_placed(a: &Analysis, first: bool) -> Vec<UnitRef> {
    let g = Graph::new(a);
    let n = g.nodes.len();
    let is_test: Vec<bool> = g.nodes.iter().map(|&r| unit(a, r).test).collect();
    let base: Vec<usize> = (0..n).filter(|&i| !is_test[i]).collect();
    let mut at = vec![usize::MAX; n];
    for (k, &i) in base.iter().enumerate() {
        at[i] = k;
    }
    let (mut head, mut tail) = (Vec::new(), Vec::new());
    let mut next_to = vec![Vec::new(); base.len()];
    for i in (0..n).filter(|&i| is_test[i]) {
        let targets = g.uses[i].iter().map(|&(b, _)| at[b]).filter(|&p| p != usize::MAX);
        match (first, if first { targets.min() } else { targets.max() }) {
            (_, Some(p)) => next_to[p].push(i),
            (true, None) => head.push(i),
            (false, None) => tail.push(i),
        }
    }
    let mut out: Vec<usize> = head;
    for (k, &b) in base.iter().enumerate() {
        if !first {
            out.push(b);
        }
        out.extend(&next_to[k]);
        if first {
            out.push(b);
        }
    }
    out.extend(tail);
    out.into_iter().map(|i| g.nodes[i]).collect()
}

/// Facts per file and unit that need the texts: import-only units and public definition
/// changes. `files` must be the inputs `a` was analyzed from, in the same order.
pub fn unit_flags(files: &[FileInput], a: &Analysis) -> Vec<Vec<UnitFlags>> {
    a.files
        .iter()
        .zip(files)
        .map(|(fr, f)| {
            let texts = [f.old, f.new];
            let line = |side: Side, l: u32| texts[side.index()].filter(|t| l < t.line_count()).map(|t| t.line(l)).unwrap_or("");
            let go = f.lang == Some("go") || f.path.ends_with(".go");
            fr.units
                .iter()
                .map(|u| {
                    let (mut imports, mut other, mut public) = (false, false, false);
                    for &i in &u.lines {
                        let cl = &fr.lines[i as usize];
                        let t = line(cl.side, cl.line);
                        match classify(t, f.lang, go) {
                            LineKind::Import => imports = true,
                            LineKind::Neutral => {}
                            LineKind::Other => other = true,
                        }
                        if let Some(item) = f.items[cl.side.index()].iter().find(|it| it.lines.start == cl.line) {
                            let s = t.trim_start();
                            public |= s.starts_with("pub ")
                                || s.starts_with("export ")
                                || s.starts_with("public ")
                                || (go && item.name.starts_with(|c: char| c.is_uppercase()));
                        }
                    }
                    UnitFlags { import_only: imports && !other, public_api: public }
                })
                .collect()
        })
        .collect()
}

enum LineKind {
    Import,
    /// Blank, comment, closing brackets, or a continuation of a multi-line import list.
    Neutral,
    Other,
}

/// Best effort, by line prefixes of the common languages.
fn classify(line: &str, lang: Option<&str>, go: bool) -> LineKind {
    let t = line.trim();
    if t.is_empty() || text::is_comment(t, lang) {
        return LineKind::Neutral;
    }
    let t = text::strip_comment(t, lang).trim_end();
    // Visibility in front of re-exports: `pub use`, `pub(crate) use`, `export ... from`.
    let mut b = t;
    if let Some(r) = b.strip_prefix("pub") {
        if let Some(r) = r.strip_prefix(' ') {
            b = r.trim_start();
        } else if r.starts_with('(')
            && let Some(k) = r.find(')')
        {
            b = r[k + 1..].trim_start();
        }
    }
    b = b.strip_prefix("export ").unwrap_or(b);
    let starts = ["use ", "import ", "#include", "#import", "extern crate ", "require ", "require(", "require_relative ", "@import "];
    let toks = text::tokens(b);
    let go_spec = go
        && matches!(toks.as_slice(),
            [Tok::Str(s)] | [Tok::Ident(_), Tok::Str(s)] | [Tok::Punct('.'), Tok::Str(s)] if s.starts_with(['"', '`']));
    if starts.iter().any(|p| b.starts_with(p))
        || (b.starts_with("from ") && b.contains(" import "))
        || (b.starts_with("using ") && b.ends_with(';') && !b.contains('('))
        || b.starts_with("} from ")
        || b.starts_with("* from ")
        || b.contains("= require(")
        || go_spec
    {
        return LineKind::Import;
    }
    // `foo::{a, b},`, `a,`, `)`, `};`: no colon except in `::`.
    let list_like = toks.iter().all(|t| matches!(t, Tok::Ident(_) | Tok::Punct(':' | ',' | '{' | '}' | '*' | ')' | ';')))
        && !b.replace("::", "").contains(':');
    if list_like { LineKind::Neutral } else { LineKind::Other }
}

/// Severity weights for the risk score.
fn weight(s: Severity) -> f32 {
    match s {
        Severity::High => 5.0,
        Severity::Medium => 2.0,
        Severity::Low => 1.0,
    }
}

/// Risk without the public API term (that needs [`unit_flags`]); see [`risk_with`].
pub fn risk(a: &Analysis, churn: &dyn Fn(&str) -> u32) -> Vec<Vec<f32>> {
    risk_with(a, &[], churn)
}

/// Risk score per file per unit (indices as in `a.files[f].units`):
///
/// `2·findings + ln(1 + commits) + ln(1 + fan_in) + 2·public + 0.5·√cost`
///
/// - `findings`: severity weights (High 5, Medium 2, Low 1) of the findings on the unit's line
///   ranges,
/// - `commits`: `churn(path)`, the commits that touched the file (from git history),
/// - `fan_in`: other units that use a name this unit defines,
/// - `public`: 1 when `flags` marks a changed public definition,
/// - `cost`: the unit's reading cost.
///
/// So one High finding outweighs a few hundred plain lines. Noise units, import-only units and
/// generated files get 0.
pub fn risk_with(a: &Analysis, flags: &[Vec<UnitFlags>], churn: &dyn Fn(&str) -> u32) -> Vec<Vec<f32>> {
    let g = Graph::new(a);
    let mut out: Vec<Vec<f32>> = a.files.iter().map(|f| vec![0.0; f.units.len()]).collect();
    let mut findings: Vec<Vec<&crate::Finding>> = vec![Vec::new(); a.files.len()];
    for x in &a.findings {
        if let Some(v) = findings.get_mut(x.file as usize) {
            v.push(x);
        }
    }
    let churn: Vec<f32> = a.files.iter().map(|f| (churn(&f.path) as f32).ln_1p()).collect();
    for (i, &r) in g.nodes.iter().enumerate() {
        let (f, u) = (r.0 as usize, unit(a, r));
        if a.files[f].generated || u.noise.is_some() || flag(flags, r).import_only {
            continue;
        }
        let found: f32 = findings[f]
            .iter()
            .filter(|x| match x.side {
                Side::Old => u.old.contains(&x.line),
                Side::New => u.new.contains(&x.line),
            })
            .map(|x| weight(x.severity))
            .sum();
        let public = if flag(flags, r).public_api { 2.0 } else { 0.0 };
        out[f][r.1 as usize] =
            2.0 * found + churn[f] + (g.used_by[i].len() as f32).ln_1p() + public + 0.5 * u.cost.max(0.0).sqrt();
    }
    out
}

/// The highest unit risk per file, for the file-list tint.
pub fn file_risk(risk: &[Vec<f32>]) -> Vec<f32> {
    risk.iter().map(|v| v.iter().copied().fold(0.0, f32::max)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Finding, Item, analyze};
    use fastdiff_core::{DiffOptions, FileDiff, TextFile, diff_texts};

    struct Src {
        path: &'static str,
        old: TextFile,
        new: TextFile,
        diff: FileDiff,
        items: [Vec<Item>; 2],
    }

    fn item(name: &str, lines: std::ops::Range<u32>) -> Item {
        Item { name: name.into(), kind: "function".into(), lines }
    }

    /// A file from two texts; `items` are on the new side (the old side has none).
    fn src(path: &'static str, a: &str, b: &str, items: Vec<Item>) -> Src {
        let (old, new) = (TextFile::from_string(a.into()), TextFile::from_string(b.into()));
        let diff = diff_texts(&old, &new, &DiffOptions::default());
        Src { path, old, new, diff, items: [Vec::new(), items] }
    }

    fn inputs(s: &[Src]) -> Vec<FileInput<'_>> {
        s.iter()
            .map(|s| FileInput {
                path: s.path,
                old_path: None,
                old: Some(&s.old),
                new: Some(&s.new),
                diff: &s.diff,
                items: [&s.items[0], &s.items[1]],
                lang: Some("rust"),
            })
            .collect()
    }

    fn unit_named(a: &Analysis, name: &str) -> UnitRef {
        tree(a).into_iter().find(|&r| unit(a, r).symbol == name).unwrap_or_else(|| panic!("no unit {name}"))
    }

    /// cli.rs defines `parse_args`, server.rs `serve`, main.rs `main` uses both and has an
    /// unrelated function.
    fn project() -> Vec<Src> {
        vec![
            src("src/cli.rs", "", "pub fn parse_args() -> Args {\n    Args::default()\n}\n", vec![item("parse_args", 0..3)]),
            src(
                "src/main.rs",
                "",
                "fn main() {\n    let args = parse_args();\n    serve(args);\n}\nfn unrelated() {\n    println!(\"x\");\n}\n",
                vec![item("main", 0..4), item("unrelated", 4..7)],
            ),
            src("src/server.rs", "", "fn serve(args: Args) {\n    listen(args.port);\n}\n", vec![item("serve", 0..3)]),
        ]
    }

    #[test]
    fn callee_before_caller() {
        let s = vec![src(
            "cli.rs",
            "",
            "fn main() {\n    let a = parse_args();\n}\nfn parse_args() -> Args {\n    Args::default()\n}\n",
            vec![item("main", 0..3), item("parse_args", 3..6)],
        )];
        let a = analyze(&inputs(&s));
        let (main, parse) = (unit_named(&a, "main"), unit_named(&a, "parse_args"));
        assert_eq!(order(&a, Order::Tree, &[], &[]), [main, parse]);
        assert_eq!(order(&a, Order::Dependencies, &[], &[]), [parse, main]);
    }

    #[test]
    fn a_cycle_keeps_tree_order() {
        // c uses a, a and b use each other: the cycle comes first, in tree order, then c.
        let s = vec![src(
            "x.rs",
            "",
            "fn c() {\n    alpha();\n}\nfn alpha() {\n    beta();\n}\nfn beta() {\n    alpha();\n}\n",
            vec![item("c", 0..3), item("alpha", 3..6), item("beta", 6..9)],
        )];
        let a = analyze(&inputs(&s));
        let (c, alpha, beta) = (unit_named(&a, "c"), unit_named(&a, "alpha"), unit_named(&a, "beta"));
        assert_eq!(order(&a, Order::Dependencies, &[], &[]), [alpha, beta, c]);
    }

    #[test]
    fn groups_say_why() {
        let s = project();
        let a = analyze(&inputs(&s));
        let (parse, main, serve, unrelated) =
            (unit_named(&a, "parse_args"), unit_named(&a, "main"), unit_named(&a, "serve"), unit_named(&a, "unrelated"));
        assert_eq!(a.groups.len(), 2, "{:#?}", a.groups);
        let g = &a.groups[0];
        assert_eq!(g.units, [parse, serve, main]);
        assert_eq!(g.title, "`parse_args` and 2 more");
        assert_eq!(g.why, ["", "defines `serve`, used by `main` in main.rs", "uses `parse_args` (changed in cli.rs)"]);
        assert_eq!(a.groups[1].units, [unrelated]);
        assert_eq!(a.groups[1].title, "main.rs › unrelated");
        assert!(a.groups.iter().all(|g| !g.noise && g.why.len() == g.units.len()));
    }

    #[test]
    fn noise_goes_last() {
        let s = project();
        let mut a = analyze(&inputs(&s));
        let (parse, main, serve, unrelated) =
            (unit_named(&a, "parse_args"), unit_named(&a, "main"), unit_named(&a, "serve"), unit_named(&a, "unrelated"));
        a.files[parse.0 as usize].units[parse.1 as usize].noise = Some(Noise::Format);
        a.groups = groups(&a);
        let last = a.groups.last().unwrap();
        assert!(last.noise);
        assert_eq!(last.title, NOISE_TITLE);
        assert_eq!(last.units, [parse]);
        assert_eq!(last.why, ["formatting only"]);
        assert_eq!(order(&a, Order::Groups, &[], &[]), [serve, main, unrelated, parse]);

        // Import-only units, found from the texts.
        let mut s = vec![src(
            "lib.rs",
            "fn a() {\n    1\n}\n",
            "use std::fmt;\nuse std::io::{\n    Read,\n};\npub fn a() {\n    2\n}\n",
            vec![item("a", 4..7)],
        )];
        s[0].items[0] = vec![item("a", 0..3)];
        let files = inputs(&s);
        let a = analyze(&files);
        let flags = unit_flags(&files, &a);
        let imports = tree(&a).into_iter().find(|&r| unit(&a, r).symbol.is_empty()).unwrap();
        let def = unit_named(&a, "a");
        assert!(flag(&flags, imports).import_only, "{:#?}", a.files[0].units);
        assert!(!flag(&flags, def).import_only && flag(&flags, def).public_api);
        let gs = groups_with(&a, &flags);
        assert_eq!(gs.last().map(|g| (g.noise, g.units.clone())), Some((true, vec![imports])));
    }

    #[test]
    fn chapters_put_unexplained_first() {
        let s = project();
        let a = analyze(&inputs(&s));
        let (parse, main, serve, unrelated) =
            (unit_named(&a, "parse_args"), unit_named(&a, "main"), unit_named(&a, "serve"), unit_named(&a, "unrelated"));
        let chapters = vec![vec![serve, (9, 9)], vec![main, serve]];
        assert_eq!(order(&a, Order::Chapters, &chapters, &[]), [parse, unrelated, serve, main]);
    }

    #[test]
    fn tests_sit_next_to_what_they_test() {
        let s = vec![
            src(
                "tests/parse.rs",
                "",
                "fn parses_ok() {\n    parse();\n}\nfn smoke() {\n    assert!(true);\n}\n",
                vec![item("parses_ok", 0..3), item("smoke", 3..6)],
            ),
            src("src/lib.rs", "", "fn parse() {\n    one();\n}\nfn other() {\n    two();\n}\n", vec![item("parse", 0..3), item("other", 3..6)]),
        ];
        let a = analyze(&inputs(&s));
        let (ok, smoke, parse, other) =
            (unit_named(&a, "parses_ok"), unit_named(&a, "smoke"), unit_named(&a, "parse"), unit_named(&a, "other"));
        assert!(unit(&a, ok).test && !unit(&a, parse).test);
        assert_eq!(order(&a, Order::TestsFirst, &[], &[]), [smoke, ok, parse, other]);
        assert_eq!(order(&a, Order::TestsLast, &[], &[]), [parse, ok, other, smoke]);
    }

    #[test]
    fn a_high_finding_outranks_size() {
        let mut big = String::from("fn big() {\n");
        for i in 0..40 {
            big.push_str(&format!("    let value_{i} = compute(first, second, third, {i});\n"));
        }
        big.push_str("}\nfn small() {\n    let _ = save();\n}\n");
        let s = vec![src("a.rs", "", &big, vec![item("big", 0..42), item("small", 42..45)])];
        let mut a = analyze(&inputs(&s));
        let (b, sm) = (unit_named(&a, "big"), unit_named(&a, "small"));
        a.findings.push(Finding {
            kind: "swallowed_error".into(),
            severity: Severity::High,
            file: 0,
            side: Side::New,
            line: 43,
            message: "An error is dropped.".into(),
            related: None,
        });
        let r = risk(&a, &|_| 3);
        let score = |x: UnitRef| r[x.0 as usize][x.1 as usize];
        assert!(score(sm) > score(b), "{r:?}");
        assert!(score(b) > 0.0);
        assert_eq!(order(&a, Order::Risk, &[], &r), [sm, b]);
        assert_eq!(file_risk(&r), [score(sm)]);

        a.files[0].units[b.1 as usize].noise = Some(Noise::Format);
        assert_eq!(risk(&a, &|_| 3)[0][b.1 as usize], 0.0);
    }

    #[test]
    fn every_order_lists_every_unit_once() {
        let s = project();
        let a = analyze(&inputs(&s));
        let mut all = tree(&a);
        all.sort();
        for o in Order::ALL {
            let mut v = order(&a, o, &[vec![(1, 0), (1, 0)]], &[]);
            v.sort();
            assert_eq!(v, all, "{}", o.label());
        }
    }
}
