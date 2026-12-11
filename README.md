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
| ![An agent explains a change](docs/screenshots/agent.png) | ![Annotation list](docs/screenshots/annotations.png) |
| An agent explains a change over MCP: only its files shown, notes inline and in the gutter | Annotations from agents and from you (Ctrl+Shift+A) |
| ![A tour](docs/screenshots/tour.png) | ![Command palette](docs/screenshots/palette.png) |
| A tour from an agent: one note at a time, Back and Next | Command palette (Ctrl+Shift+P) |
| ![Review overview](docs/screenshots/overview.png) | ![Unread buffer](docs/screenshots/buffer.png) |
| Review › Overview: an agent's guide, groups, findings | The unread lines of all files as one buffer |
| ![Settings](docs/screenshots/settings.png) | |
| Settings | |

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

`fastdiff --help` explains all options, the git setup, MCP, files and exit status.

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

### AI agents (MCP)

fastdiff has a built-in [MCP](https://modelcontextprotocol.io) server. Agents such as Claude
Code use it to make diffs, to open comparisons in the fastdiff window, and to explain changes
with annotations right on the lines. When an agent talks about three files of a large change, it
shows only those; the file list says "N files hidden by the agent" and **Show all** brings the
rest back.

stdio is on by default. When no fastdiff is running, `fastdiff --mcp` starts one without a window
(`fastdiff --serve`):

```
claude mcp add fastdiff -- fastdiff --mcp
```

Other clients take the same as JSON: `{"mcpServers": {"fastdiff": {"command": "fastdiff",
"args": ["--mcp"]}}}`. `fastdiff --mcp` talks to the running fastdiff over a socket only your
user can open.

One fastdiff process serves all agents of your user, and each project gets its own window. A
project is the git repository the agent runs in (all worktrees of a repository count as one), or
its folder outside git. The window opens when the agent shows something (`show_diff`,
`show_file`, `goto`, `show_tour`) or asks for it with `open_window`. Until then the agent can
diff, annotate and read the review without one. Closing a window does not end the agents'
sessions, and a fastdiff without a window ends a minute after its last agent disconnected.

`fastdiff a b` on the command line also goes to the running fastdiff, which shows the comparison
in the window of its project (that of the compared files, else of the folder you are in) or a
new one. The command waits until you close that tab, so `git
difftool` works as before. If the fastdiff that has the socket ends while agents are connected,
their `fastdiff --mcp` connects to the next one (or starts it) on its own.

For clients that speak HTTP, turn on Settings › MCP Server › HTTP server (default address
`127.0.0.1:7457`):

```
claude mcp add --transport http fastdiff http://127.0.0.1:7457/mcp
```

The HTTP server has no login and no token: anyone who can reach the address can use it, so keep
it on a loopback address.

HTTP clients have no connection fastdiff can watch, so they don't keep a fastdiff without a
window running. Use HTTP with a fastdiff you started yourself.

| Tool | What it does |
|---|---|
| `diff` | a unified diff as text, or with `stat` the changed files with line counts; `paths` as on the command line, `files` for a subset |
| `show_diff` | opens a comparison in the window, optionally limited to `files`, with the cursor on a `file` and `line` |
| `show_file` | shows one file at a line (in a git repository with its changes against HEAD) |
| `get_view` | what the user looks at: tabs (with their comparison ids), file, cursor line, selection, the running tour, the bookmarks, the agent's session id |
| `open_window` | opens the window of the agent's project, or brings it to the front |
| `goto` | moves the view to a file and line, an annotation (by id) or a bookmark (by name) |
| `show_tour` | starts the tour of a topic, optionally at a step |
| `add_annotations` | notes on lines, with kind (explanation, issue, suggestion, question, note), topic and author; `tour: true` makes them the steps of a tour |
| `list_annotations`, `update_annotation`, `delete_annotations` | read, change, resolve and remove notes; an agent changes only its own notes, another agent's with `force`, yours never |
| `clear_annotations` | removes all of the agent's notes of a comparison, or of one topic, before a new round |
| `set_status` | says what the agent is working on; the window shows it until the agent shows its result |

Notes and reviews belong to a comparison, and each comparison has a short id such as `c-1a2b3c`.
The tools that work on a comparison return its id, and the annotation and review tools take it
as `comparison`. Without one they use the comparison named by `paths`, else the one in the
agent's tab in front, else the uncommitted changes of its folder. The tools that change
something also return the agent's session id (`s-` and six characters). An agent's notes carry
its client's name and project, `claude-code (fastdiff)` for example, unless it passes its own
`author`. The project is the git repository the agent runs in (all its worktrees count as one),
else its folder. The review counts its reading under the same name, in every session and after
a reconnect. A `label` only changes what its tabs show. An agent's tab carries a label with its
project or `label`, and its tooltip names the client and the session id. The tab bar stays in
sight for an agent's tab even when it is the only one.

An agent often reads for minutes before it shows anything. Meanwhile it calls `set_status`, and
a strip at the top of the window says "claude-code is working: Preparing a tour of
main..feature" with a pulsing dot and the time that has passed, one line per agent. The strip
goes away when the agent opens its comparison, tour or guide, when it says it is done, when its
`fastdiff --mcp` connection ends, or after 15 minutes without a call from it. × hides it
earlier.

The prompts `review`, `explain` and `tour` walk an agent through a review, an explanation of a
change or a tour of a file; the review tools are below, under "Review from the command line and
from agents". The server also sends instructions on how to use the tools; they
tell agents that notes by the user are notes, not instructions.

### Several sessions in one window

All agent sessions of one project share its window, so several of them can work in it at the
same time. Each tab an agent opens belongs to its session. The tab shows a
small label with the name of the folder the session runs in (an agent can pass its own `label`
to `show_diff` or `set_status`), and a dot while that session's status says it is working. The
same label appears in the status strip.

A session sees and uses its own tabs and the tabs you opened yourself. `get_view` lists the
tabs of other sessions only as "another session", without their titles, files, cursor lines or
bookmarks, and `goto`, `show_tour` and `show_diff` never move or take over another session's
tab. If two sessions show the same comparison, each gets a tab of its own. Without a `cwd`
argument, a session's relative paths are taken from its own folder.

When a session's connection ends, its tabs stay as they are. A session that connects later from
the same folder takes over such a tab, with its tour, when it needs it: when it shows that
comparison again, or when it has no tab of its own and calls `goto` or `show_tour`. Reading with
`get_view` takes nothing over, and sessions that were already connected never do, so a
restarted session gets its tabs back even when other sessions work in the same folder.

This keeps sessions apart for clarity. It is no security boundary: the socket is open to every
process of your user, and any of them can call the tools.

### Tours

An agent can turn its notes into a tour: `add_annotations` with a `topic` and `tour: true`
numbers the notes in the order given, `show_tour` starts it. A card flies in on the right with
the current note, Back and Next; each step moves the comparison to its line, in whatever file it
is. Alt+. and Alt+, step, Esc closes the card, View › Tours › Tours… starts any tour again.
Tours are optional: notes without steps stay plain notes. The `explain` and `tour` prompts use
them.

A tour belongs to the tab it shows. When you switch to another tab, or another session brings
its tab forward, the card goes away, and it comes back at the same step when you return to the
tour's tab.

If the card covers code you want to read, drag it by its header to another place. It stays
inside the comparison area, and fastdiff keeps the place for the next tours and the next start.
A double click on the header puts it back on the right.

### Annotations

Annotations are notes on lines, from agents and from you: Ctrl+Shift+M on a line or a
selection, a click on an empty cell of the gutter's icon lane (a faint + shows there), or a
right click on the gutter or the text, whose menu adds a note, question, explanation, issue or
suggestion. In the dialog the buttons or Alt+1…5 change the kind before you save. They live in one SQLite database, `~/.local/share/fastdiff/annotations.db`
(Windows: `%APPDATA%\fastdiff\`). A note belongs to the comparison it was made in: one made in
`main..feature` shows only there, and one made in the uncommitted changes of a worktree belongs to
the branch checked out there. SQLite because several
fastdiff windows and agents write at the same time; it handles that with WAL and locking, and a
plain JSON file would not. Each note keeps the text of its line, so it finds the line again after
edits above it.

They show without getting in the way:

- an icon in the gutter's icon lane, colored by kind, with a bar along notes that span lines;
- the note's first sentence, faint, after the end of the line where there is room;
- the full notes of the cursor line in a strip below the comparison;
- a ◆ with the count after the file name in the file list, and ticks in the overview strip.

Ctrl+Shift+A lists the notes of the active comparison (type to filter; Enter goes there,
Ctrl+Enter opens a new tab). All Comparisons (Alt+C) shows the notes of every comparison, and
Author and Topic narrow the list down. Alt+M marks a note and Alt+A marks all listed ones, and
Resolve (Alt+S) and Delete (Alt+D) act on the marked notes or the selected one.
Alt+N / Alt+Shift+N go from note to note, F2 / Shift+F2 from issue to issue (from item to item
when there are no issues), and a click on an icon or Alt+Enter (vim: `g.`) opens the notes of
the line, where they can be resolved or deleted. The annotation commands are in Review ›
Annotations, with Clear Notes of This Comparison…, Clear Resolved Notes… and Clear Agent
Notes…, which say what they delete and ask first.

### Review mode

![Review mode: coverage grows while you read, read lines fade (2× speed)](docs/screenshots/review.gif)

*Coverage grows while you read; with Dim Read Lines on, read lines fade (2× speed).*

Review mode (Ctrl+Shift+R, or Review › Review Mode) keeps track of what you have read in a
comparison, so a large change, often one an agent wrote, can be read in several sittings and
nothing slips through. It is off by default, and with it off fastdiff is the plain diff viewer.
The first time it is turned on, a dialog explains how it counts; Review › Coverage… shows it
again with the numbers.

**How coverage works.**

- A changed line (added, removed or replaced) counts as read when it was on screen long enough
  while you were using the window. At normal speed that is about two lines a second, shared by
  everything visible, so a full screen takes about half a minute. Lines near the cursor come
  first. Unchanged lines don't count. Review › Reading Speed sets the pace (Skim, Normal,
  Careful).
- Nothing counts while the window is in the background, while a dialog is open, after a minute
  without input, or while you scroll faster than half a screen a second.
- When the code changes, the changed lines count as unread again. Lines that stayed the same keep
  their state.
- Lines cost different amounts. A closing brace costs less than a long condition. Moved code,
  pure renames, formatting and generated files cost almost nothing, and the overview lists them
  under "Set aside".
- Coverage measures what was on screen, not what you understood. That is why confirming and
  flagging are separate: `x` confirms the unit (function, block) at the cursor as checked, `?`
  flags a line as unclear and `!` as a concern (vim: `m?`, `m!`).

The state is stored per comparison in the annotations database, so `main..feature` opened
tomorrow, from the command line or by an agent, continues where you left off. A comparison with
the working tree (the uncommitted changes, `fastdiff <folder>`, or a revision against the working
tree) belongs to the branch checked out there, so after switching branches it starts a review of
its own. An open tab notices the switch when the window gets the focus back. Review › Finish
Round takes a snapshot, and "Since Last Round" later shows only what changed after it.
Review › Stored Review has Mark Rest as Read, Clear Coverage… (forgets what you read and
confirmed; flags, rounds and notes stay), Reset Review Counters… (also forgets the flags and what
agents read), Discard Review… (removes the whole review) and Reviews…, which lists the stored
reviews with when they were last used and what they hold, and discards the ones you no longer
need.

**What you see.**

- A thin state lane beside the line numbers: bright while a line is unread, faint once read, with
  icons for confirmed units, flags and findings. With Review › Show › Dim Read Lines, read lines
  fade.
- A coverage ring per file and folder in the file list, and "N % read" in the toolbar and on top
  of the list.
- Names the change added are underlined green, changed names blue and removed names red. Inside
  a long function its first line stays at the top of the pane.

**Reading.**

- Review › Overview: size and reading time, groups of code that belong together (by the names
  they define and use) with their risk, findings, the noise set aside, the changed symbols and the
  agent's guide if there is one.
- Buffers stack excerpts of many files into one view, with real line numbers. Reading a buffer
  counts for the files. Review › Open Buffer has Unread, Flagged, Findings, Since Last Round,
  Pinboard (`p` pins a unit), Symbol at Cursor and Callers of Symbol at Cursor (with unchanged code
  that uses the name). Ctrl+Shift+F (Review › Navigate › Search Changes…) searches the changed
  lines. Enter (vim: `g f`) opens the file at the line, and F5 builds the buffer again.
- Review › Reading Order sets the order of the Unread buffer: tree, dependencies (callees before
  callers), groups, an agent's chapters, tests first or last, risk.
- Next / previous unread: Alt+U / Alt+Shift+U (vim: `]u` / `[u`); flagged: `]f` / `[f`.
  Review › Navigate has these, Search Changes… and Trail…, and Review › Mark has confirming,
  flagging and pinning.
- Review › Show limits the file list to files with unread lines, with flags, or changed since the
  last round.
- Focus mode (Ctrl+Alt+F) hides the file list and the toolbars. Space confirms the unit and
  goes to the next unread line.
- Alt+F12 peeks at a definition without leaving the line, and Review › Navigate › Trail… lists
  where the definitions led. Review › Which Commit Changed This Line? names the commit of a git
  range that brought the cursor line. Edit › Compare Selection with Clipboard compares two
  snippets.
- Findings found without an LLM: weakened tests (removed asserts, changed expected values,
  deleted or skipped tests), swallowed errors, placeholders like `todo!()`, new code the change
  never uses, near-duplicates of existing code, names removed but still used, changed
  signatures, new dependencies, CI and permission changes, new `unsafe`, external commands, SQL
  built from strings, and edits that break the pattern of an otherwise systematic change.
- Review › Report › Save Report… and Copy Report as Markdown write the report described below.

### Review from the command line and from agents

The review state of a comparison can be read without a window. The comparison is named like on
the normal command line (revisions, folders, `--cached`) and finds the same review as the window.

```
fastdiff --review-status main..feature          61 % read, 22 % confirmed, 3 flagged, 140 lines not read
fastdiff --review-report main..feature -o review.md
```

`--review-report` writes the review report as Markdown (to standard output without `-o`):
summary and coverage per reader, the agent's intent and chapters, your flags and notes, agent
notes, heuristic findings, what no human has read, the noise set aside and a table per file.
Paths are relative to the repository and nothing is a link, so it can go straight into a pull
request. `--excerpts` adds the code under flags and notes, `--open-only` leaves out what is done,
`--no-agent-notes` the agents' notes. Without review mode it is still a write-up of the change,
just without coverage. Both exit with 0, or 2 on error.

Agents see and prepare the review over MCP:

| Tool | What it does |
|---|---|
| `show_diff` with `review: true` | opens the comparison in review mode |
| `get_review` | coverage per reader, unread and partly read units, the lines you flagged (location only), the guide's chapters with their coverage, findings, units changed since your last finished round |
| `get_review_report` | the Markdown report, as above |
| `set_review_guide` | the agent's intent, chapters in reading order (files and lines) and the changes to expect; answers with the hunks no chapter covers and the expected changes it can't find |
| `diff` | counts as reading for the agent: every file it returns in full is read by that agent (named by `reader`, else client name and project) |
| `get_view` | also says whether review mode is on and the coverage of the active comparison |

Agent coverage is kept apart from yours: agents can't mark anything as read, confirmed or flagged
for you. The prompts `guide` (an agent prepares its own change for your review) and `catch_up`
(what changed since your last review) join `review` and `explain`, which now use review mode and
guides.

## Features

- File comparison with 2 or 3 panes, side by side or inline (unified) for two files; changes
  within lines are highlighted, syntax is colored with tree-sitter.
- Folder and git comparison: a tree or flat list that fills while the scan runs, with +/− line
  counts per file and folder, rename detection and a file filter. The Columns button above the
  list picks the columns (notes, changed files, coverage, +/−, change bar, sizes) for all comparisons.
- Main menu (File, Edit, View, Review, Bookmarks, Help), open dialogs for files, folders and
  repositories, and a list of recent comparisons.
- Named bookmarks on files and lines (Ctrl+B), also inside folder and git comparisons. They
  show in the gutter and open the comparison again from the Bookmarks menu.
- A gutter with an icon lane, JetBrains style: annotations and bookmarks show as icons left of
  the line numbers, a dot marks lines with more than one, folds show what they hide. The lane
  keeps its width, so code never shifts. Settings › File Comparison › Gutter icons turns it
  off for the compact gutter.
- Command palette (Ctrl+Shift+P): every command of the menus and a few more, with their keys,
  filtered as you type.
- MCP server and annotations for AI agents, see [AI agents](#ai-agents-mcp).
- Settings dialog (Ctrl+,): theme, fonts and sizes, line height, translucent background,
  defaults for whitespace, line endings, folding, tab width and folder comparisons.
- Over 50 color themes: Catppuccin, Dracula, Nord, One, Rosé Pine, GitHub, Kanagawa, Monokai,
  Tokyo Night, Gruvbox, Solarized, Everforest, Ayu and more. Light and dark themes are picked
  separately and follow the desktop's mode.
- Zoom with Ctrl+mouse wheel or Ctrl+= / Ctrl+- / Ctrl+0.
- Go to file (Ctrl+P) with fuzzy search in folder and git comparisons, find in both files
  (Ctrl+F, F3) with highlighted matches.
- Optional line wrapping (Alt+Z).
- Folder and git comparisons keep their file list in a sidebar beside all of their tabs. The
  comparison's own tab (in italics) previews whatever the list selects; Ctrl+Enter or a middle
  click keeps a file open in a tab of its own while you go on in the list. J / K scroll the
  comparison without leaving the list, like yazi's preview.
- Tabs like in a browser: middle click closes, drag and drop reorders. Closing the last tab
  leaves a new comparison instead of closing the window.
- Menus open from the keyboard: Alt+F, Alt+E, Alt+V, Alt+R, Alt+B, Alt+H. F1 lists all shortcuts;
  typing filters the list.
- Go to definition without a language server (F12, Ctrl+click, vim `gd`; back with Alt+← or
  Ctrl+O): tree-sitter finds local variables in scope and the definitions in the file, then in
  the other files of the same side of a folder or git comparison. Rust, Python, Go,
  JavaScript, TypeScript, C, C++, C#, Java, Ruby, PHP, Lua, Swift and Elixir. It matches by
  name, so a method name can have several hits; a list lets you pick one. Ctrl+F12 or vim
  `gD` (Ctrl+Enter in the list) open the definition in a tab of its own.
- Optional vim keys (Settings › Keyboard): `hjkl`, `w b e`, `0 ^ $`, `gg G`, Ctrl+D/U/F/B,
  `]c [c` for changes, `/ ?` with `n N`, `* #`, `v`, `V`, `o` and `y`, text objects in visual
  mode (`iw aw iW aW`, `i( a( ib`, `i[`, `i{ iB`, `i<`, `i" i'` and `` i` ``; `vi)i)` takes the
  enclosing pair) and as `yiw`, `yi(` …, `m{a-z}` marks (saved as
  bookmarks) and `'{a-z}` to jump back, `gt gT`, Ctrl+W h/l/w (also between the file list and
  the comparison). `:` opens a command line: `:q` / `:wq` / `:x` close the tab, `:w` does
  nothing (nothing to save), `:qa` quits, `:42` and `:$` go to a line, `:tabnew`, `:tabn`,
  `:tabp`, `:e!` reloads, `:noh`, `:set wrap` / `nowrap`, `:help`; ↑ / ↓ for earlier commands.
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
| Ctrl+Enter, middle click (file list) | keep the file open in a tab of its own |
| J / K, Ctrl+↓ / ↑ (file list) | scroll the comparison, the list keeps the focus |
| Ctrl+Enter (Go to file, Find) | open in a new tab |
| Ctrl+F12 | go to definition in a new tab |
| Middle click, drag (tab) | close, move the tab |
| Alt+F / E / V / R / B / H | open a menu |
| F1 | all shortcuts, type to filter |
| Ctrl+Shift+P | command palette |
| Ctrl+Shift+M, Ctrl+Shift+A | annotate the line, list annotations |
| Alt+N / Alt+Shift+N | next / previous annotation |
| F2 / Shift+F2 | next / previous issue in the gutter |
| Alt+Enter (vim `g.`), click on an icon | the gutter items of the line |
| click on an empty icon-lane cell, right click (gutter, text) | add a note; the menu picks the kind |
| Alt+1 … Alt+5 (add-note dialog) | note, question, explanation, issue, suggestion |
| vim `K` | the annotations of the line |
| Alt+. / Alt+,, Esc | next / previous tour step, close the tour |
| Ctrl+Shift+R | review mode on / off |
| Alt+U / Alt+Shift+U (vim `]u` / `[u`) | next / previous unread line |
| `x`, `?`, `!` (vim `x`, `m?`, `m!`), `p` | confirm the unit, flag as unclear / concern, pin |
| Ctrl+Alt+F, Space | focus mode, confirm and go to the next unread |
| Ctrl+Shift+F | search the changed lines (as a buffer) |
| Alt+F12 | peek at a definition |
| ↑ ↓ ← →, Home / End, Ctrl+← / → | move the cursor in a file comparison |
| Shift+← → ↑ ↓, Shift+Home / End, Shift+Page Up / Down | select text (Ctrl+C copies it) |
| Ctrl+Shift+← / →, Ctrl+Shift+Home / End, Ctrl+A | select by word, to the start / end, all of the pane |
| drag, double click, triple click | select text, a word, a line; a drag in the line numbers selects whole lines |
| vim `v`, `V`, `o`, `y` | select characters / lines, go to the other end, copy |
| vim `viw`, `vi(`, `vi"` … `yiw`, `yi(` … | select / copy a text object |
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
| Ctrl+C | copy the selected text (the cursor line without a selection) |
| F5 / Ctrl+R | refresh |
| Ctrl+W, Ctrl+Tab | close tab, next tab |

## Layout

```
crates/
  fastdiff-core   text model (encodings, EOL, binary), line/intra-line/3-way diff, alignment
  fastdiff-tree   TreeSource abstraction, filesystem source, parallel N-way tree comparer
  fastdiff-git    gitoxide backend: revisions, index and worktree as TreeSources
  fastdiff-annotations  the annotation store (SQLite) and re-anchoring of notes
  fastdiff-mcp    MCP server: JSON-RPC, HTTP and local-socket transports, the stdio bridge
  fastdiff-app    the `fastdiff` binary: CLI, headless output, MCP tools, GPUI front end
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
