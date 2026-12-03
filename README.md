# fastdiff

A fast diff tool for files, directories and git revisions, in the spirit of Meld, built in Rust
on [GPUI](https://github.com/zed-industries/zed) and
[gpui-component](https://github.com/longbridge/gpui-component). No GTK. Runs on Linux (Wayland
and X11) and Windows.

Speed is the main feature:

- Every diff, scan and highlight runs off the UI thread, and results stream in while the scan is
  still going.
- Directory compare walks both trees in parallel and checks size before content. A content
  compare stops at the first differing byte.
- Git compares skip identical subtrees by tree id, so `main..feature` costs time proportional to
  the change, not to the size of the repository. In the working tree, the index stat cache tells
  which files are unchanged without reading them.
- Line diffs use imara-diff (Histogram). Intra-line highlights and syntax colors are computed only
  for the rows on screen.

## Usage

```
fastdiff a.txt b.txt              compare two files
fastdiff a.txt base.txt b.txt     3-way compare (middle = base)
fastdiff dirA dirB [dirC]         compare directories
fastdiff main..feature            compare two git revisions
fastdiff main...feature           compare feature against merge-base(main, feature)
fastdiff main feature             same as main..feature
fastdiff HEAD~3                   compare a revision with the working tree
fastdiff --cached                 compare HEAD with the index (staged changes)
fastdiff                          inside a repository: uncommitted changes
fastdiff -C path/to/repo v1..v2   use another repository
```

Headless output for scripts and benchmarks. The exit status is 0 when the inputs are equal, 1
when they differ and 2 on error.

```
fastdiff --brief dirA dirB        list differing files, like diff -rq
fastdiff --stat main..feature     list changes with +/- line counts
fastdiff --json main..feature     the same as JSON
fastdiff --quick dirA dirB        trust size + mtime instead of reading content
```

### git difftool / mergetool

```ini
[diff]
    tool = fastdiff
[difftool "fastdiff"]
    cmd = fastdiff \"$LOCAL\" \"$REMOTE\"
```

`git difftool -d` works as well, but `fastdiff a..b` does the same without temporary
directories.

## Keyboard

| Keys | Action |
|---|---|
| Alt+↓ / Alt+↑, Ctrl+D / Ctrl+E, F7 / Shift+F7 | next / previous change |
| Alt+Shift+↓ / Alt+Shift+↑ | next / previous changed file |
| ↑ ↓ ← → Enter | move, collapse, expand, open in the file tree |
| Ctrl+F | filter files |
| Ctrl+Shift+L | tree / flat list |
| Ctrl+Shift+S | show identical files |
| Ctrl+Shift+Z | fold unchanged regions |
| Ctrl+Shift+W | cycle whitespace handling |
| Ctrl+C | copy selected lines |
| F5 / Ctrl+R | refresh |
| Ctrl+W, Ctrl+Tab | close tab, next tab |

## Layout

```
crates/
  fastdiff-core   text model (encodings, EOL, binary), line/intra-line/3-way diff, alignment
  fastdiff-tree   TreeSource abstraction, filesystem source, parallel N-way tree comparer
  fastdiff-git    gitoxide backend: revisions, index and worktree as TreeSources
  fastdiff-app    the `fastdiff` binary: CLI, headless output, GPUI front end
```

See `PLAN.md` for the design and `docs/research.md` for background.

## Building

```
cargo build --release
```

GPUI needs Vulkan on Linux and DirectX on Windows. On Linux you also need the usual
Wayland/X11/xkbcommon/fontconfig development packages.

Not done yet: editing and merging (push/pull of chunks, saving, mergetool output), hg/svn.

## License

MIT OR Apache-2.0
