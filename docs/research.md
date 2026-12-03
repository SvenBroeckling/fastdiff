# fastdiff research notes (2026-12-03)

Condensed findings from three research passes: Meld feature set, fast diff techniques, Rust GUI frameworks.

## 1. Meld: what it does

Source read at main `35d6164` (2026-11-24, 3.99.0, GTK4 port; last release 3.24.x is GTK3).

### Modes
- File compare: 1–3 panes. In 3-way, each outer pane is diffed against the middle (base); no direct left↔right diff.
- Folder compare: 2–3 panes.
- VC view: single folder/file argument. Backends: git, hg, bzr, svn, darcs, cvs.
- Image compare (since 3.23). Archive compare via gvfs (main branch only).
- Blank comparisons (`@blank`), auto-merge (3 files, middle = result, unresolvable lines marked `(??)`).

### CLI
- Args: none | `<path>` (VC view) | `<a> <b> [<c>]`.
- `-L/--label` (repeatable), `-n/--newtab`, `-a/--auto-compare` (open all differing files of a folder compare), `-o/--output`, `--auto-merge`, `--diff a b [c]` (repeatable, extra tabs), `--comparison-file X.meldcmp`.
- The process lives until the primary tab closes and reports an exit status (git relies on it).
- git: `meld $LOCAL $REMOTE`; mergetool `meld [--auto-merge] --output=$MERGED $LOCAL $BASE $REMOTE`; `git difftool -d` builds temp trees (worktree side symlinked).

### File diff
- Algorithm: pure-Python Myers O(NP). Prefix/suffix trim, then drop lines unique to one side. Runs cooperatively on the UI thread.
- Editing re-diffs only the region between neighbouring chunks.
- Inline highlight: char 3-mer prefilter in a multiprocessing worker, only for replace chunks, capped at 20k chars. Lines > 16 KiB abort loading with a prompt.
- Sync points: user-placed anchors that split the diff.
- Linkmap: Bézier bands between panes, action gutter (push/pull/delete/insert).
- Overview map: chunk map / compact / full source map.
- Merge actions: push/pull chunk (Alt+←/→), copy above/below, delete chunk, merge all from side, merge all non-conflicting (3-way).
- Chunk types insert/delete/replace/conflict; next/prev conflict. Undo grouped across panes.
- Text filters: regexes, matched text dimmed and excluded. Whitespace ignoring is done through filters. Separate "ignore blank lines".
- "Identical" / "differ only in line endings" / "identical but filters may mask" messages.
- GtkSourceView syntax highlighting, encoding detection with per-pane re-encode, binary prompt, newline type preserved, file monitoring with reload bar.
- Save / save as / save all / revert, "format as patch" dialog, find/replace, go to line, swap panes, lock scrolling, zoom, open externally, copy path.

### Folder compare
- Eager full recursive walk on the UI thread (also scans one-sided dirs). `listdir` + `lstat`, regular files and dirs only.
- Name filters (glob on basename only): backups, OS metadata, VCS dirs, binaries, media. Status filters: same / modified / new.
- Equality: shallow mode = size + mtime within resolution (default 100 ns, -1 = size only). Otherwise size → 4 KiB chunked byte compare (mmap above 4 KiB) → if differing and text, normalise (newlines, blank lines, regex filters) → "SameFiltered".
- States: normal, nochange (same after filtering, italic), new, modified, error, nonexistent, empty. 3-way: no indication which pair differs.
- Name matching: case-insensitive option, NFC normalisation, warnings for shadowed names.
- Symlinks followed with loop guard, or ignored.
- Actions: compare, mark + compare-marked (unaligned pairs), copy left/right, delete to trash, expand/collapse, open externally, swap, refresh, next/prev change.
- Columns: size, mtime, permissions.

### VC view (git)
- Subprocess calls: `update-index --refresh`, `diff-index --cached HEAD`, `diff-files -0`, `ls-files --others`, `cat-file blob HEAD:path`, `show :1/2/3:path`, `merge-file -p --diff3`.
- Actions: commit, pull, push, add, remove, revert, resolve, unstage, delete. Console shows commands run.
- Compares only HEAD vs worktree, conflicts as 3-way. **No ref/branch/commit compare** (issues #3, #308, #642), no index-vs-HEAD view, no history.

### Not in Meld (feature requests)
Context folding / changes-only view (#36), difference count (#677), patience/histogram (#77), move detection, case-insensitive content diff (#128), HTML export (#551), multithreaded folder compare (#365), progress (#270), stdin input (#441), trailing newline visibility (#134).

### Pain points
- Large files: slow above ~10k lines (#121), CSV 25× slower than CompareIt (#138), 15 MB file 30+ min (#905), quadratic replace-all (#947).
- Folders: single-threaded, eager, UI-blocking. 76k entries took 30+ min (meld-list 2016). Slow interaction after large compares (#1011, #1015).
- fd leaks / hangs (#885, #923, #960, #987).
- Windows: DLL load failures (#1006), Defender false positive (#1000), slow startup (#326, #625), no portable build (#205).

## 2. Fast diffing

### Line + intra-line diff
- **imara-diff 0.2** (Histogram): interned tokens, git-style Myers heuristics, used by Zed, Helix, gitoxide. With gix use its fork **gix-imara-diff 0.3.4**.
- **similar 3.2.1** (2026-10): Histogram, deadlines, `InlineChangeOptions`, `WhitespaceMode`, 3-way `TextMerge`. Candidate for whitespace modes, merge, deadline-bounded diffs. Benchmark against imara on our corpus.
- `dissimilar` for short char-level diffs.
- Zed's recipe: Histogram line diff; word diff only inside small hunks (≤5–8 lines, ≤512 bytes) with language-aware word tokens.
- Pathological: trim prefix/suffix, binary = NUL in first 8000 bytes (memchr), long lines (>10 KB) get line diff only plus capped token diff in the visible window, deadlines on huge inputs.

### Directory compare
- Best shape: **dual-tree merge-walk** (read_dir both sides, sort, merge-join by name, recurse on rayon). Streams results; identical subtrees cost one listing. Fallback: jwalk; use `ignore`'s gitignore matcher.
- Metadata is the main cost. Linux: d_type free, statx per file. Windows: std `read_dir` uses `FindFirstFileExW(FindExInfoBasic)` and `DirEntry::metadata()` costs no extra syscall; add `FIND_FIRST_EX_LARGE_FETCH` via windows-sys; **never** `fs::metadata(path)` per file (handle open → Defender scan).
- Levels: name/type → size → (opt.) size+mtime → content. mtime granularity: FAT 2 s, NTFS 100 ns.
- Content: direct chunked byte compare of both files with early exit (256 KiB–1 MiB chunks). Hashing only for persistent cache (key dev/inode/size/mtime) and move detection: xxh3-128 (`xxhash-rust`). mmap only for large files.
- Git worktree: use the index stat cache (gix-status) → unchanged files get their OID without reading.

### Git ref comparison
- **gix 0.91** (2026-11): `diff_tree_to_tree` with rename/copy tracking. Skips identical subtrees by OID → cost scales with the change, not the repo. `repo.status()` gives TreeIndex (staged) and IndexWorktree items. `diff_resource_cache()` for lazy blob loading with filters and binary detection.
- Gaps: rename detection keeps first candidate only, no fsmonitor/split-index/sparse-index, `gix status` sometimes slower than git (#1771).
- Fallback: `git diff --raw -z -M`, `git status --porcelain=v2 -z`, `git cat-file --batch`.
- git2 0.21 works but is C and slower moving.
- Native ref syntax: `a..b`, `a...b` (merge-base), `--cached`; keep difftool/`--dir-diff` compatibility.

### Text handling
- Encoding: BOM → UTF-8 validation (simdutf8) → chardetng 1.0 → encoding_rs.
- Read-only view: raw bytes + line-offset index (memchr). Editing: ropey.
- EOL: normalise for comparison only, keep original bytes.
- Highlighting: tree-sitter (tree-house / arborium) on visible lines plus margin, off-thread; syntect + two-face as simpler fallback. Cap by line length.

### References
Zed `buffer_diff`/`text_diff` (best GUI reference), difftastic (limits/fallbacks), delta (line pairing), gitui (async git), Helix (diff gutter). Existing Meld-likes in Rust: `mergers` (GTK4), meld-rs (GTK4), GitComet (GPUI, AGPL; do not copy code), OxideMerge / dir-merge (egui, small), winxmerge (Slint).

## 3. GUI framework

| Framework | Version | Notes |
|---|---|---|
| GPUI + gpui-component ("GPUI Kit") | Kit 0.12.0 (2026-11-30), pins `gpui-pre =0.3.15` | Zed-grade text, Wayland/X11/Windows, virtual list/tree, canvas paths. Kit code editor: rope, tree-sitter, range decorations, gutter marks, `SpacerMap` (filler rows). AccessKit, IME. Apache-2.0. Risks: churn (official gpui crate stale, standalone release pending; gpui-pre / gpui-ce split), needs Vulkan/DX11, large binary. Zed's `editor` crate is GPL – do not use. |
| egui/eframe | 0.38.0 (2026-12-01) | Mature, regular releases, trivial custom painting and sync scrolling, idle = 0 CPU, glow fallback. Risks: merge editor must be custom-built (TextEdit lays out whole buffer); "tool UI" look, softer text on 100 % DPI Windows. |
| iced | 0.14.0 (2025-12) | text_editor + highlighter, canvas. No accessibility, no gutter/spacer API, yearly releases. |
| Slint | 1.19.1 | Native look, accessible, but no code editor, no canvas, no tree view. |
| Others | – | Xilem (not ready), Dioxus/Blitz (beta), Makepad (drifted), Floem (stalled), Freya/vizia (too small), Tauri (WebKitGTK on Linux → violates no-GTK). |

rfd (file dialogs) uses xdg-portal by default, no GTK.
