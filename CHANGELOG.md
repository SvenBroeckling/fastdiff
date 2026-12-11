# Changelog

All notable changes to fastdiff. The downloads are on the release pages of [Forgejo](https://lorebase.eu/sven/fastdiff/releases) and GitHub.

## 0.4.0 (2026-12-11)

### Agents (MCP)
- fastdiff no longer opens a window just because an agent connected. `fastdiff --mcp` starts `fastdiff --serve` when no fastdiff is running, a process without a window. A window opens when an agent shows something (`show_diff`, `show_file`, `goto`, `show_tour`) or calls the new tool `open_window`. Until then agents can diff, annotate and read the review, and `get_view` says that no window is open. The process ends a minute after its last window and its last agent are gone.
- Each project has its own window: the git repository the agent runs in (all its worktrees count as one), or its folder outside git. Agents of one project share the window, as before.
- `fastdiff a b` goes to the running fastdiff, which shows the comparison in the window of its project or a new one. The command waits until you close that tab, so `git difftool` works as before.
- When the fastdiff an agent talks to ends, its `fastdiff --mcp` connects to the next one (or starts it) and goes on. Requests that were waiting at that moment get an error. A fastdiff that finds the socket taken takes it over once its owner ends.
- Every comparison has a short id (`c-1a2b3c`). The tools that work on a comparison return it, `get_view` lists it for each tab, and the annotation and review tools take it as `comparison`. Without it they use the comparison `paths` name, else the agent's tab in front. Notes an agent adds belong to that comparison, and `list_annotations` and `delete_annotations` stay inside it unless asked for `"all"`.
- An agent changes and deletes only its own notes. Another agent's need `force: true`, and notes by you are never touched. New tool `clear_annotations`: an agent removes its notes of a comparison (or of one topic) before a new round. The prompts use it.
- Agents count as one reader in a review across their sessions: their client's name and project (`claude-code (fastdiff)`, the git repository they run in, else their folder), no longer a new reader for every connection. The same name is the default author of their notes, and a session `label` doesn't change it. Tools that change something return the session id (`s-` and six characters). `diff` names the comparison id in a line before the patch.
- Notes an agent puts on a comparison of git revisions keep the text of their line from that revision (with `side: "old"`, from the old one), not from the file on disk. Before, they could show as outdated or move to another line.
- A `label` an agent gives with `set_status` before its project has a window names its tab once the window opens. Before, the tab showed the folder's name.
- Existing reviews merge the readers of single agent connections (`claude-code (3f2a9c1b)`) into one per agent and project, and their guides with them, so "Read by" lists get shorter. This happens each time fastdiff opens its database, so it also catches what an older fastdiff still running writes. Outside git, the project is the folder holding the compared paths. In the comparison an agent works on, notes it made under its client's name alone count as its own.
- `fastdiff --mcp` and the command line connect only to a socket that belongs to your user. Without `XDG_RUNTIME_DIR` the socket is in the shared temp folder, where another user could otherwise place one first.
- An agent's tab shows the session id in the tooltip of its label, and the status strip shows it after the label. An agent's tab keeps the tab bar even when it is the only tab, so the label stays in sight.

### Window
- The View menu no longer scrolls. Ignore (whitespace, line endings, case, blank lines), File List (tree or flat, expand, collapse, identical files), Tours and Zoom are submenus now, and the command palette lists their commands there. The keys stay the same.
- The Bookmarks menu lists up to 16 bookmarks, so it doesn't scroll either. With more, its last entry More Bookmarks… opens Manage Bookmarks.
- Manage Bookmarks… scrolls through all bookmarks. It used to show only the first 11 or so.

### Annotations
- A note belongs to the comparison it was made in and shows only there: a note made in `main..a` no longer shows in `main..b`. A note made in the uncommitted changes of a worktree belongs to the branch checked out there. The update deletes every existing note once, because the old notes have no comparison. Restart running fastdiff windows after updating: an older fastdiff that is still running can't add notes to the updated database.
- The Annotations list (Ctrl+Shift+A) shows the notes of the active comparison. All Comparisons (Alt+C) shows every note, and Author and Topic narrow the list down. Alt+M marks a note, Alt+A marks all listed ones, and Resolve (Alt+S) and Delete (Alt+D) act on the marked notes or the selected one.
- Review › Annotations › Clear Notes of This Comparison…, Clear Resolved Notes… and Clear Agent Notes… delete notes of the active comparison in one go. They list who wrote what goes and ask first.
- The annotation commands moved from the Edit menu to the submenu Review › Annotations, and the command palette lists them there. Their keys stay the same.

### Review mode
- A review of a comparison with the working tree (the uncommitted changes, `fastdiff <folder>`, or a revision against the working tree) belongs to the branch checked out there. After switching branches, opening the comparison starts a review of its own. A file tab that is already open follows the switch when the window gets the focus back.
- Review › Stored Review › Reset Review Counters… forgets what everyone read, agents included, and the confirmations and flags, after a dialog that lists what goes. Rounds, guides, pinboards and notes stay.
- The Review menu no longer scrolls. Navigate (next and previous unread or flagged, Search Changes…, Trail…), Mark (confirm, flag, pin), Report and Stored Review (Mark Rest as Read, Clear Coverage…, Reset Review Counters…, Discard Review…, Reviews…) are submenus now, and the command palette lists their commands there. The keys stay the same.
- Review › Stored Review › Reviews… lists the stored reviews with when they were last used, what you read, confirmed and flagged, and who else read them. Discard… removes one.

## 0.3.2 (2026-12-06)

### Tours
- Drag the tour card by its header when it covers the code. It stays inside the comparison area, also when the window gets smaller, and keeps its place for the next tours and after a restart. A double click on the header puts it back.

## 0.3.1 (2026-12-06)

### Agents (MCP)
- Several agent sessions can now share one window without getting in each other's way. A tab belongs to the session that opened it and shows its label (the name of the folder the session runs in, or the `label` it passes to `show_diff` or `set_status`), with a dot while it works. A tour stays in its tab: when another session brings its own tab forward, the card goes away and comes back at the same step when you return. A session sees and uses only its own tabs and yours. `get_view` lists other sessions' tabs only as "another session" and leaves out their files, cursor lines and bookmarks, and showing a comparison another session has open gives a tab of its own. `fastdiff --mcp` now tells the window the folder it runs in: relative paths default to it, and a session that reconnects from the same folder takes its old tabs back when it shows their comparison again or needs a tab for `goto` or `show_tour`. This keeps sessions apart for clarity and is no security boundary, since any process of your user can use the socket.

## 0.3.0 (2026-12-05)

### File comparison
- Select text, not only whole lines, in a file comparison: Shift+←/→/↑/↓, Ctrl+Shift+←/→, Shift+Home/End, Ctrl+Shift+Home/End and Ctrl+A like in an editor, a drag in the text, a double click for a word and a triple click for a line. Ctrl+C and Edit › Copy copy exactly the selected characters. In vim mode `v` selects characters (`V` still lines, `o` goes to the other end), and visual mode knows the text objects `iw aw iW aW`, `i( a( ib`, `i[ a[`, `i{ a{ iB`, `i< a<`, `i" i'`, `` i` `` and their `a` forms; `vi)` again takes the enclosing pair, `yiw` and `yi(` copy without visual mode. Without vim the cursor can now stand after a line's last char, and ← / → go on to the next or previous line.
- Add notes from the gutter: a click on an empty cell of the icon lane (it shows a faint +) annotates that line or the selected lines, and a right click on the gutter or the text opens a menu with Add Note…, Add Question…, Add Explanation…, Add Issue… and Add Suggestion…, the line's items, Add Bookmark… and (in the text) Copy. The add dialog lets you pick the kind with its buttons or Alt+1…5; until now it always saved a note.

### Folder and git comparison
- The file list no longer cuts names short: columns that are empty for every listed file (notes, changed files) take no room, and the +/− cells are only as wide as their numbers. A Columns button above the list picks which columns are shown (notes, changed files, coverage, lines, change bar, sizes); the choice is saved for all comparisons.

### Fixes
- The window could freeze for good when a folder or git comparison finished its scan while the window was redrawn (two locks taken in opposite orders).
- An agent's status could stay up to 15 minutes when the agent closed its stdio connection while `set_status` was still running. A connection's end now reaches the window only after its tool calls were answered (or at most 5 seconds later).

## 0.2.2 (2026-12-05)

### Agents (MCP)
- New MCP tool `set_status`: an agent says what it is working on before it researches, and a strip at the top of the window shows "<agent> is working: <message>" with the elapsed time, so the window no longer looks idle. It goes away when the agent shows its comparison, tour or guide, says it is done, disconnects or stays quiet for 15 minutes; × hides it. The server instructions and the prompts `review`, `explain`, `guide`, `catch_up` and `tour` tell agents to call it first. The `review` prompt now opens the comparison in review mode at the end, with its notes, instead of at the start.

### Fixes
- A middle click on a comparison's own tab closed every file tab kept open from it. It now closes only the clicked tab, the same as the close button and Ctrl+W; the navigator brings the comparison's tab back when you select a file.

## 0.2.1 (2026-12-04)

### Review mode
- **Review mode** (Ctrl+Shift+R, Review menu, Alt+R) tracks which changed lines you have actually read: on screen long enough while you use the window, at a pace you set (Skim, Normal, Careful). Off by default. A dialog explains how it counts the first time; Review › Coverage… shows it again with the numbers.
- Coverage per file and folder as rings in the file list, "N % read" in the toolbar, a state lane beside the line numbers. Dim Read Lines fades what you have read.
- `x` confirms a unit as checked, `?` and `!` flag a line as unclear or worrying. Finish Round, Since Last Round, Mark Rest as Read, **Clear Coverage…** and Discard Review… are in the Review menu. The state is stored per comparison, so a review continues tomorrow, from the command line or by an agent.
- **Overview**: size and reading time, groups of code that belong together with their risk, findings, the noise set aside (moves, renames, formatting, generated files), changed symbols and an agent's guide.
- **Buffers** stack excerpts of many files into one view: Unread, Flagged, Findings, Since Last Round, Pinboard, Symbol at Cursor, Callers of Symbol at Cursor. Ctrl+Shift+F searches the changed lines.
- Reading orders (tree, dependencies, groups, an agent's chapters, tests first or last, risk), Review › Show filters, focus mode (Ctrl+Alt+F), next / previous unread (Alt+U).
- Names the change added, changed or removed are underlined in green, blue and red. A long function's first line stays at the top of the pane. Alt+F12 peeks at a definition; Review › Trail… lists where definitions led.
- Findings without an LLM: weakened tests, swallowed errors, placeholders, unused new code, near-duplicates, removed names still in use, changed signatures, new dependencies, CI and permission changes, `unsafe`, external commands, SQL built from strings, broken patterns in systematic changes.
- Review › Which Commit Changed This Line?, Edit › Compare Selection with Clipboard.
- **Report**: Review › Save Report… and Copy Report as Markdown, for a pull request.

### Command line and agents (MCP)
- `fastdiff --review-status` and `--review-report` read the review without a window.
- New MCP tools `get_review`, `get_review_report` and `set_review_guide`; `show_diff` takes `review: true`; `diff` counts as reading for the agent, kept apart from your coverage. New prompts `guide` and `catch_up`.
- Topics and tours belong to a project, so the same topic in two repositories stays separate.
- A tour shows a loading hint while the agent prepares it.

### Fixes
- Alt+B and Alt+H opened the wrong menus.
- After a file filter or a new buffer the keyboard focus could be lost.
- The first changed file did not open when it was inside new folders.
- Long paths in file headers are shortened to the parts that tell the sides apart; the annotation list shows paths inside the project.

### Releases
- The GitHub mirror builds and attaches the same release files as Forgejo.

## 0.2.0 (2026-12-04)

### AI agents (MCP)
- **Local MCP server**: agents connect over stdio with `fastdiff --mcp`, which starts fastdiff if it is not running. It is on by default. An HTTP server without login is optional (Settings › MCP).
- **Tools**: `diff`, `show_diff`, `show_file`, `get_view`, `goto`, `show_tour` and tools to add, list, update and delete annotations. **Prompts**: review, explain, tour.
- Agents can limit the file list to the files they talk about. The list then says "N files hidden by the agent", and Show all brings back the rest.
- `goto` moves the view to a file and line, to an annotation or to a bookmark.

### Annotations
- Notes on lines, written by agents or by you (Ctrl+Shift+M). They are stored in a local SQLite database and find their line again after edits.
- Each note shows its gist inline, its full text in a panel for the cursor line, and a badge in the file list. All notes are in a list (Ctrl+Shift+A). Alt+N / Alt+Shift+N go to the next or previous note, and vim `K` opens the notes of the line.
- **Tours**: an agent can put notes in order. A card on the right then shows one note at a time with Back and Next (Alt+. / Alt+,), and the view moves to each step. Esc closes the card, and View › Tours… starts a tour again.

### Gutter, palette, help
- **Gutter icon lane** for annotations and bookmarks. A fold shows what it hides, and the overview strip has ticks. Hover shows a list; a click, Alt+Enter or vim `g.` opens the items of a line. F2 / Shift+F2 step through problems.
- **Command palette** (Ctrl+Shift+P) with every menu command and its key.
- `fastdiff --help` covers git setup, agents (MCP), files, environment and exit status.

### Tabs and navigation
- Folder and git comparisons keep their file list in a sidebar next to all their tabs. The comparison's own tab previews the selection. Ctrl+Enter or a middle click opens a file in a tab of its own.
- J / K and Ctrl+Up/Down in the file list scroll the comparison.
- Tabs: a middle click closes a tab, and drag and drop reorders them. Closing the last tab leaves a new comparison instead of closing the window.
- **Vim command line** on `:` with history: `:q`, `:wq`, `:x`, `:w`, `:qa`, `:{line}`, `:$`, `:tabnew`, `:tabn`, `:tabp`, `:e!`, `:noh`, `:set wrap`, `:help`.
- gD / Ctrl+F12 go to a definition in a new tab. Ctrl+Enter in Go to file, Find and the list of definitions opens a new tab.
- Menu mnemonics Alt+F/E/V/B/H. The F1 help filters as you type. Esc closes dialogs reliably.

## 0.1.3 (2026-12-04)

- **Go to definition without a language server**: F12, Ctrl+click or vim `gd` on a name.
  - Local variables and parameters jump to their definition in the enclosing scope; otherwise the definitions of the file (functions, types, constants, …).
  - In folder and git comparisons, the other files of the same side are searched too; the hit opens at its line.
  - Several hits open a list to pick from, nearby files first.
  - Rust, Python, Go, JavaScript, TypeScript, C, C++, C#, Java, Ruby, PHP, Lua, Swift and Elixir. It matches by name, so a common method name can have several hits.
- **Back and forward** after go to definition: Alt+← / Alt+→ (vim: Ctrl+O / Ctrl+I), across files too.

## 0.1.2 (2026-12-03)

- **Alt+1** moves the focus between the file list and the comparison.
- **One click on a folder's chevron** opens or closes it.
- **Middle click on a file** opens it in a new tab (in the background, next to the current one).
- **Vim Ctrl+W h/l/w** also moves between the file list and the comparison.

## 0.1.1 (2026-12-03)

- **Cursor in file comparisons:** arrows, Home/End, Ctrl+←/→, Page Up/Down. Shift+↑/↓ selects lines (Ctrl+C copies them), Ctrl+↑/↓ scrolls without moving the cursor.
- **Vim keys** (optional, Settings › Keyboard or Edit › Vim Mode): `hjkl`, `w b e`, `0 ^ $`, `gg G`, Ctrl+D/U/F/B, `]c [c` for changes, `/ ?` with `n N`, `* #` for the word under the cursor, `V` and `y`, `m{a-z}` marks (saved as bookmarks) and `'{a-z}` to jump back, `gt gT`, Ctrl+W h/l, `zR zM` in the file tree.
- **Find** in both files (Ctrl+F, F3 / Shift+F3) with highlighted matches.
- **Go to file** (Ctrl+P) with fuzzy search in folder and git comparisons.
- **Line wrapping** (Alt+Z or the Wrap button, also a setting).
- **Expand all / collapse all** folders in the tree (buttons, Ctrl+Shift+] / Ctrl+Shift+[).
- **New toolbars with icons:** the tree options sit right-aligned; the file view groups navigation, view and ignore options and wraps when the window is narrow.
- The translucent background now also works in the main window, not only in the settings dialog.
- File names stay visible in a narrow file tree.
- The debs are stripped (16 MB instead of 46 MB).

## 0.1.0 (2026-12-03)

First release of fastdiff, a fast diff tool for files, folders and git revisions in the spirit of Meld, written in Rust on GPUI (no GTK).

### Compare

- Files with 2 or 3 panes, side by side or inline; changes within lines highlighted, syntax colored with tree-sitter
- Folders: streaming tree or flat list with +/− line counts, rename detection, file filter
- Git revisions: `fastdiff main..feature`, `main...feature`, `HEAD~3`, `--cached`, or plain `fastdiff` for uncommitted changes; identical subtrees are skipped by tree id
- Headless `--brief`, `--stat` and `--json` with diff-style exit codes; works as git difftool

### Interface

- Main menu, recent comparisons, named bookmarks on files and lines
- Settings dialog, 50+ color themes (Catppuccin, Dracula, Nord, Rosé Pine, GitHub, Kanagawa, Tokyo Night, Gruvbox, Solarized …), zoom with Ctrl+wheel
- Translucent blurred window on compositors with blur support

### Speed

Release build, ComfyUI repository: `--stat v0.3.0..HEAD` (1347 files) 0.50 s vs 1.66 s for `git diff --stat`; two 1M-line files in 0.5 s vs 1.0 s for GNU diff.

Not included yet: editing and merging, hg/svn.
