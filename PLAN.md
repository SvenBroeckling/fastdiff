# fastdiff – plan

A fast, cross-platform (Linux + Windows) diff and merge tool in the spirit of Meld, without GTK. The focus is on directory compare and git ref compare. Research notes are in `docs/research.md`.

## Goals

1. **Speed.** The UI thread never waits on I/O or diffing. Results stream in. Work scales with the size of the change, not the size of the input.
2. **Overview.** At a glance you see which files changed, how much, where in each file, and what kind of change it is (added, removed, renamed, modified, only whitespace or EOL).
3. **Git refs as first-class inputs.** `fastdiff main..feature` works directly, without temp directories.
4. **Meld parity** for file and directory compare and merging, then go beyond it where Meld is weak.

Non-goals for v1: hg/svn/bzr, image compare, archive compare, structural (AST) diff, a commit/history UI.

## Performance budgets

These are checked in CI against a fixed corpus. The corpus uses Linux kernel tags because they are big, public and realistic.

| Case | Budget |
|---|---|
| Cold start to first frame | < 150 ms |
| 2 files of 100k lines, full line diff | < 50 ms |
| Intra-line highlight | only for visible chunks, < 1 ms per screen |
| `v6.12..v6.13` changed-file list (gix tree diff, renames) | < 300 ms |
| Directory compare, 2 × 80k files, quick mode (size+mtime), warm cache | < 1 s to complete, first rows < 50 ms |
| Same, content mode, identical trees | bound by disk read speed, all cores |
| Scrolling 3 panes + linkmap | holds the display refresh rate |

Tooling: criterion benches in `fastdiff-core`, hyperfine for the CLI, and a frame-time overlay in debug builds.

## Architecture

A Cargo workspace. All engine crates are GUI-agnostic and usable headless, so the GUI framework stays replaceable.

```
crates/
  fastdiff-text    bytes + line index, encoding detection, EOL, binary detection
  fastdiff-diff    line diff (imara-diff Histogram), intra-line, 3-way, filters, sync points
  fastdiff-tree    "tree source" abstraction + dual merge-walk + compare levels
  fastdiff-git     gix backend: ref parsing, tree/index/worktree sources, blob loading
  fastdiff-app     GUI
  fastdiff         binary: CLI parsing, difftool/mergetool entry, headless --stat/--json
```

### Central abstraction: `TreeSource`

Directory compare and git ref compare are the same problem: two (or three) trees of named entries. Each side is a `TreeSource`:

- `FsDir(path)`: filesystem directory.
- `GitTree(repo, oid)`: commit or tree from a ref.
- `GitIndex(repo)`: the staging area.
- `GitWorktree(repo)`: a filesystem dir backed by the index stat cache, so unchanged files get their OID without being read.

Each entry exposes name, kind, size, mtime and an optional **content id** (git OID). The comparer uses the cheapest test both sides support:

1. Both sides have a content id: compare OIDs. This needs no I/O, and identical subtrees are skipped entirely, as with gix tree diff.
2. Otherwise use the configured level: size → size+mtime → content (parallel chunked byte compare with early exit).
3. Optional filtered compare (EOL, whitespace, regex filters) for files whose bytes differ.

Comparing `main` vs a working copy of another checkout, or a ref vs an arbitrary directory, then works automatically.

### Threading

- Background executor (rayon pool + channel to UI). Every job carries a generation number so stale results are discarded when the user changes inputs.
- The directory walk streams `TreeDelta` batches to the UI. Rows appear while scanning, with progress shown as a count and a rate.
- File diffs run off-thread, and big files are shown progressively. Intra-line and syntax highlighting are computed lazily for the viewport plus a margin.
- A persistent content-hash cache (xxh3-128, keyed by dev/inode/size/mtime) makes re-compares of large trees instant. It is optional and stored in the cache dir.

### Text model

- Read-only view: mmap'd or read bytes plus a memchr line index. No rope and no copying.
- Editing (merge): switch the pane to a rope (ropey) on first edit, and re-diff incrementally between neighbouring unchanged anchors, as Meld does.
- Encoding: BOM → UTF-8 check (simdutf8) → chardetng → encoding_rs. The original encoding and EOL are kept on save.
- Limits instead of prompts. Lines over 10 KB get no syntax highlighting, and intra-line diff only within the visible window. Binary files get a hex/size/hash summary and no prompt.

## GUI

### Framework: GPUI + gpui-component (GPUI Kit), behind a spike

Recommendation: GPUI. It renders text at Zed quality on Wayland, X11 and Windows. The Kit already has the hard parts:
- a large-file code editor with range decorations, gutter marks and spacer rows (filler lines for alignment),
- virtual lists and trees,
- canvas paths for the linkmap,
- AccessKit and IME.

The risks are API churn and a Vulkan/DX11 requirement. We mitigate them as follows:
- Pin exact versions.
- Keep all GUI code in `fastdiff-app`, with view models defined in the engine crates.
- Start with a **one-week spike (M0)** that must pass a hard bar: 3 synced panes of 100k lines with linkmap and filler rows at full frame rate, plus a 100k-row virtual tree. If GPUI fails it, or the churn is unbearable, fall back to **egui**. With egui we would write a custom line-virtualized diff pane, which we partly need anyway.

Zed's own `editor` crate is GPL and won't be used. GitComet (GPUI, AGPL) can be studied but not copied.

### Layout

```
┌──────────────────────────────────────────────────────────────────────────┐
│ [main ▾] ⇄ [feature ▾]   ● 142 files  +3 812 −1 205  ⟳ 37 renamed   ⌕ ⚙  │
├───────────────────────┬──────────────────────────────────────────────────┤
│ Changes (tree / flat) │  src/diff.rs ── main         │ │  feature        │
│ ▾ src            +210 │  41  fn foo() {              ╲ │ 41 fn foo() {   │
│   ● diff.rs   M  +12−4│  42 -  let a = 1;             ╲│ 42+  let a = 2; │▌
│   ✚ tree.rs   A  +198 │  43    bar(a)                 ││ 43   bar(a)     │▌
│   ⟳ git.rs ← vcs.rs R │  …   ┄┄ 820 unchanged lines ┄┄ (click to expand) │
│ ▸ docs           +4−1 │                                                  │
│ ≈ Cargo.lock  EOL-only│                                         overview │
├───────────────────────┴──────────────────────────────────────────────────┤
│ 3/12 changes · UTF-8 · LF │ Histogram │ ignore: ws, EOL     Ln 42, Col 7 │
└──────────────────────────────────────────────────────────────────────────┘
```

Overview features (several are things Meld lacks):
- **Change list** for dir and git compares. Tree or flat view, per-file +/− counts as mini bars, status icons, renames shown as `old → new` with similarity %. Classes like "whitespace-only" or "EOL-only" are dimmed. Instant fuzzy filter.
- **Status filters** as toggle chips: modified / added / removed / renamed / identical / errors, plus glob filters (gitignore syntax).
- **Folded unchanged regions** with configurable context lines, expandable inline (Meld #36).
- **Overview map** per file. In folder view, a heat column per directory shows where changes concentrate.
- **Diff counts** everywhere (Meld #677). In 3-way, mark which pair differs (Meld #168).
- **Split / unified toggle** for the same file.
- **Command palette** (Ctrl+Shift+P) and Meld-compatible shortcuts (Alt+↑/↓ changes, Ctrl+J/K conflicts, Alt+←/→ push/pull).
- Light/dark theme following the OS. Font and tab-width preferences.

## Modes and CLI

```
fastdiff                          # start page: recent comparisons, open dialogs
fastdiff A B [C]                  # files or directories, 2/3-way (auto-detected)
fastdiff main..feature            # git: ref vs ref (two-dot)
fastdiff main...feature           # git: merge-base(main, feature) vs feature
fastdiff HEAD~3                   # git: ref vs worktree
fastdiff --cached                 # git: HEAD vs index
fastdiff                          # inside a repo with changes: working changes view
fastdiff -o OUT LOCAL BASE REMOTE [--auto-merge]   # mergetool
fastdiff --dir-diff ...           # accepts git difftool -d temp dirs
fastdiff --stat / --json A B      # headless, for scripting and benchmarks
-L label (repeatable), -n (new tab in running instance), --diff A B [C] (repeatable)
```

Git config snippets for `difftool`/`mergetool` (with `trustExitCode`) go in the README. Exit status is meaningful: 0 for identical, 1 for differences, as with diff(1); for mergetool, success means the result was saved.

## Milestones

**M0 – GUI spike (≈1 week).** GPUI Kit prototype: synced 3 panes, filler rows, linkmap, overview, 100k-row tree. Go/no-go on the framework.

**M1 – Engine, headless.**
- `fastdiff-text` and `fastdiff-diff` (imara-diff Histogram, capped intra-line, filters, ignore-whitespace/EOL).
- `fastdiff-tree` (dual merge-walk on rayon, compare levels, streaming).
- `fastdiff --stat/--json`. Benchmark corpus and CI budgets. Comparison against similar 3.2 to decide on the merge algorithm.

**M2 – File compare, read-only.** 2/3 panes, alignment, linkmap, intra-line, overview map, folding, syntax highlighting (tree-sitter, viewport only), navigation, search, encodings, file watching and reload.

**M3 – Directory compare.**
- Streaming tree, filters, columns, compare-marked, open file diff in a tab.
- Copy/delete (to trash via the `trash` crate).
- Content-hash cache.
- Windows large-fetch enumeration.

**M4 – Git.**
- Ref parsing (`a..b`, `a...b`, `--cached`, worktree).
- TreeSources for tree/index/worktree, with gix tree diff and rename detection.
- Lazy blob loading.
- Working-changes view (staged / unstaged / untracked).
- Fallback to the `git` CLI where gix is lacking (sparse index, fsmonitor).

**M5 – Editing and merge.**
- Editable panes (rope), push/pull/copy/delete chunk, merge-all, undo across panes, save/revert.
- 3-way merge with conflict navigation, auto-merge, mergetool mode with `-o`.
- Sync points.

**M6 – Polish and distribution.**
- Preferences, themes, session restore, patch export.
- Single-instance `-n`.
- Windows: MSI or portable zip, signed if possible. Linux: AUR, Flatpak, AppImage.

**Later.** hg/svn backends (the `TreeSource` trait already fits), image compare, archive compare, move detection inside files, structural diff, blame/history.

## Decisions needed before M0

1. **GUI framework:** GPUI Kit with an egui fallback, as recommended. Or go straight to egui, accepting a less polished look in exchange for stability.
2. **License:** MIT/Apache-2.0 dual, recommended, is compatible with the Kit and gix. GPL would only matter if Zed's editor were reused, which is not planned.
3. **Editing priority:** read-only first (M2–M4) and merge editing later (M5), as planned. Or editing from the start.
