# fastdiff

A fast diff tool for files, directories and git revisions, in the spirit of Meld, built in Rust
on [GPUI](https://github.com/zed-industries/zed) and
[gpui-component](https://github.com/longbridge/gpui-component). No GTK. Runs on Linux (Wayland
and X11) and Windows.

![Folder comparison](docs/screenshots/folders.png)

| | |
|---|---|
| ![Git revisions, inline view, Catppuccin Mocha](docs/screenshots/git-inline.png) | ![Side by side, GitHub Light](docs/screenshots/light.png) |
| Git revisions in the inline view (Catppuccin Mocha) | Side by side (GitHub Light) |
| ![Settings](docs/screenshots/settings.png) | |
| Settings (Tokyo Night) | |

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

## Features

- File comparison with 2 or 3 panes, side by side or inline (unified) for two files; changes
  within lines are highlighted, syntax is colored with tree-sitter.
- Folder and git comparison: a tree or flat list that fills while the scan runs, with +/− line
  counts per file and folder, rename detection and a file filter.
- Main menu (File, Edit, View, Bookmarks, Help), open dialogs for files, folders and
  repositories, and a list of recent comparisons.
- Named bookmarks on files and lines (Ctrl+B), also inside folder and git comparisons. They
  show in the gutter and open the comparison again from the Bookmarks menu.
- Settings dialog (Ctrl+,): theme, fonts and sizes, line height, translucent background,
  defaults for whitespace, line endings, folding, tab width and folder comparisons.
- Over 50 color themes: Catppuccin, Dracula, Nord, One, Rosé Pine, GitHub, Kanagawa, Monokai,
  Tokyo Night, Gruvbox, Solarized, Everforest, Ayu and more. Light and dark themes are picked
  separately and follow the desktop's mode.
- Zoom with Ctrl+mouse wheel or Ctrl+= / Ctrl+- / Ctrl+0.
- Go to file (Ctrl+P) with fuzzy search in folder and git comparisons, find in both files
  (Ctrl+F, F3) with highlighted matches.
- Optional line wrapping (Alt+Z).
- Go to definition without a language server (F12, Ctrl+click, vim `gd`; back with Alt+← or
  Ctrl+O): tree-sitter finds local variables in scope and the definitions in the file, then in
  the other files of the same side of a folder or git comparison. Rust, Python, Go,
  JavaScript, TypeScript, C, C++, C#, Java, Ruby, PHP, Lua, Swift and Elixir. It matches by
  name, so a method name can have several hits; a list lets you pick one.
- Optional vim keys (Settings › Keyboard): `hjkl`, `w b e`, `0 ^ $`, `gg G`, Ctrl+D/U/F/B,
  `]c [c` for changes, `/ ?` with `n N`, `* #`, `V` and `y`, `m{a-z}` marks (saved as
  bookmarks) and `'{a-z}` to jump back, `gt gT`, Ctrl+W h/l/w (also between the file list and the comparison).
- Translucent, blurred window background like Zed, on compositors that support
  `ext-background-effect` or KDE blur (niri, KDE, Hyprland) and on Windows 11.

## Configuration

Settings, bookmarks and the recent list are JSON files in `~/.config/fastdiff/` (Linux,
`$XDG_CONFIG_HOME` is honored) or `%APPDATA%\fastdiff\` (Windows). The settings dialog writes
them; hand edits work too, missing keys take their defaults.

Extra themes go into `~/.config/fastdiff/themes/` as
[gpui-component theme files](https://github.com/longbridge/gpui-kit/tree/main/themes).
The bundled themes and their licenses are listed in
[`crates/fastdiff-app/themes/README.md`](crates/fastdiff-app/themes/README.md).

## Keyboard

| Keys | Action |
|---|---|
| Alt+↓ / Alt+↑, Ctrl+D / Ctrl+E, F7 / Shift+F7 | next / previous change |
| Alt+Shift+↓ / Alt+Shift+↑ | next / previous changed file |
| ↑ ↓ ← → Enter | move, collapse, expand, open in the file tree |
| Alt+1 | file list ↔ comparison |
| F12, Ctrl+click | go to definition |
| Alt+← / Alt+→ | back / forward after go to definition |
| Middle click (file list) | open the file in a new tab |
| ↑ ↓ ← →, Home / End, Ctrl+← / → | move the cursor in a file comparison |
| Shift+↑ / ↓, Shift+Page Up / Down | select lines (Ctrl+C copies them) |
| Ctrl+↑ / ↓ | scroll without moving the cursor |
| Ctrl+P | go to file |
| Ctrl+F, F3 / Shift+F3 | find in the file comparison, next / previous match |
| Ctrl+F (file list) | filter files |
| Alt+Z | wrap long lines |
| Ctrl+Shift+L | tree / flat list |
| Ctrl+Shift+] / Ctrl+Shift+[ | expand / collapse all folders |
| Ctrl+Shift+S | show identical files |
| Ctrl+Shift+Z | fold unchanged regions |
| Ctrl+Shift+W | cycle whitespace handling |
| Ctrl+Shift+I | side by side / inline view |
| Ctrl+B, Ctrl+Shift+B | add bookmark, manage bookmarks |
| Ctrl+N, Ctrl+O, Ctrl+Shift+O | new comparison, open files, open folders |
| Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel | zoom in / out / reset |
| Ctrl+, | settings |
| F1 | keyboard shortcuts |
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

fastdiff is available under your choice of one of these licenses:

- MIT ([LICENSE-MIT](LICENSE-MIT))
- Apache License 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- GNU General Public License 3.0 or later ([LICENSE-GPL](LICENSE-GPL))

SPDX: `MIT OR Apache-2.0 OR GPL-3.0-or-later`
