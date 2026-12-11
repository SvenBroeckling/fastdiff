//! Actions and key bindings.

use gpui::{Action, App, KeyBinding, actions};

actions!(
    fastdiff,
    [
        NextChange,
        PrevChange,
        LineDown,
        LineUp,
        PageDown,
        PageUp,
        Top,
        Bottom,
        CopySelection,
        ToggleFold,
        Refresh,
        CloseTab,
        NextTab,
        PrevTab,
        NextFile,
        PrevFile,
        SelectDown,
        SelectUp,
        Collapse,
        Expand,
        OpenSelected,
        FocusFilter,
        ToggleFlat,
        ExpandAll,
        CollapseAll,
        ToggleShowSame,
        CycleWhitespace,
        ToggleIgnoreEol,
        ToggleInline,
        ToggleIgnoreCase,
        ToggleIgnoreBlank,
        Quit,
        NewComparison,
        OpenFiles,
        OpenFolders,
        OpenRepository,
        OpenSettings,
        OpenConfigFolder,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ThemeSystem,
        ThemeLight,
        ThemeDark,
        ToggleBlur,
        AddBookmark,
        ManageBookmarks,
        ShowShortcuts,
        About,
        ToggleWrap,
        ToggleVim,
        GotoFile,
        FindText,
        FindNext,
        FindPrev,
        CursorDown,
        CursorUp,
        HalfPageDown,
        HalfPageUp,
        CursorPageDown,
        CursorPageUp,
        CursorTop,
        CursorBottom,
        CenterCursor,
        ToggleVisual,
        ToggleVisualChars,
        SwapSelectionEnds,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        SelectLineStart,
        SelectLineEnd,
        SelectTop,
        SelectBottom,
        SelectAll,
        ExitVisual,
        Yank,
        CursorLeft,
        CursorRight,
        LineStart,
        LineFirstChar,
        LineEnd,
        WordNext,
        WordPrev,
        WordEnd,
        SearchWordForward,
        SearchWordBackward,
        FindForward,
        FindBackward,
        CloseFindBar,
        ExtendDown,
        ExtendUp,
        ExtendPageDown,
        ExtendPageUp,
        PaneLeft,
        PaneRight,
        PaneNext,
        FocusNavigation,
        GotoDefinition,
        GotoDefinitionInTab,
        PeekDefinition,
        OpenCommandLine,
        CommandPalette,
        AddAnnotation,
        ShowAnnotations,
        NextAnnotation,
        PrevAnnotation,
        NextProblem,
        PrevProblem,
        LineItems,
        LineAnnotations,
        ToggleReviewMode,
        ToggleFocusMode,
        FocusConfirmNext,
        ToggleDimRead,
        CompareWithClipboard,
        WhichCommit,
        ShowOverview,
        ShowTrail,
        SaveReviewReport,
        CopyReviewReport,
        OpenExcerpt,
        OpenUnreadBuffer,
        OpenFlaggedBuffer,
        OpenFindingsBuffer,
        OpenSinceBuffer,
        OpenSymbolBuffer,
        OpenCallersBuffer,
        SearchChanges,
        OpenPinboard,
        PinUnit,
        ReviewCoverage,
        ReviewHelp,
        NextUnread,
        PrevUnread,
        NextFlagged,
        PrevFlagged,
        ConfirmUnit,
        FlagUnclear,
        FlagConcern,
        FinishRound,
        MarkRestRead,
        ClearCoverage,
        DiscardReview,
        ResetReviewCounters,
        ShowReviews,
        ClearComparisonNotes,
        ClearResolvedNotes,
        ClearAgentNotes,
        SpeedSkim,
        SpeedNormal,
        SpeedCareful,
        ShowTours,
        NextTourStep,
        PrevTourStep,
        CloseTour,
        MenuLeft,
        MenuRight,
        CloseCommandLine,
        CommandHistoryPrev,
        CommandHistoryNext,
        KeepOpen,
        ScrollPreviewDown,
        ScrollPreviewUp,
        JumpBack,
        JumpForward,
        SelectFirst,
        SelectLast,
        FocusList,
    ]
);

/// Go to definition found another file of the comparison: show `path` (in the side of file
/// pane `pane`) at `line`.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct RevealDefinition {
    pub path: String,
    pub pane: usize,
    pub line: u32,
}

/// Keep `path` of the folder or git comparison open in a tab of its own, at `line` of file
/// pane `pane` (gD, Ctrl+Enter in the find dialog).
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct OpenTabAt {
    pub path: String,
    pub pane: usize,
    pub line: u32,
}

/// Vim visual mode `i{key}` / `a{key}` (`around`): select the text object `key` (`w`, `W`,
/// a bracket or a quote, see `text_select::Object::from_key`).
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct SelectObject {
    pub key: char,
    pub around: bool,
}

/// Vim `yi{key}` / `ya{key}`: copy the text object `key` at the cursor.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct YankObject {
    pub key: char,
    pub around: bool,
}

/// Open menu `.0` of the menu bar (Alt+F and the other mnemonics).
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct OpenMenu(pub usize);

/// Vim `m{a-z}`: put mark `.0` (a bookmark) on the cursor line.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct SetMark(pub char);

/// Vim `'{a-z}`: jump to mark `.0`.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct JumpMark(pub char);

/// Jump to bookmark number `.0` (index into the bookmark list).
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct OpenBookmark(pub usize);

/// Review: read in this order (index into `fastdiff_review::order::Order::ALL`).
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct SetReadingOrder(pub usize);

/// Review › Show: 0 unread only, 1 flagged only, 2 changed since the last round.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct ShowOnly(pub usize);

/// Open recent comparison number `.0`.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct OpenRecent(pub usize);

pub fn bind(cx: &mut App) {
    let fd = Some("FileDiff");
    let tc = Some("TreeCompare");
    let ws = Some("Workspace");
    cx.bind_keys([
        KeyBinding::new("alt-down", NextChange, fd),
        KeyBinding::new("ctrl-d", NextChange, fd),
        KeyBinding::new("f7", NextChange, fd),
        KeyBinding::new("alt-up", PrevChange, fd),
        KeyBinding::new("ctrl-e", PrevChange, fd),
        KeyBinding::new("shift-f7", PrevChange, fd),
        // The cursor: arrows, Home/End, Page Up/Down; Shift extends the line selection,
        // Ctrl+↑/↓ scrolls without moving it.
        KeyBinding::new("down", CursorDown, fd),
        KeyBinding::new("up", CursorUp, fd),
        KeyBinding::new("left", CursorLeft, fd),
        KeyBinding::new("right", CursorRight, fd),
        KeyBinding::new("ctrl-left", WordPrev, fd),
        KeyBinding::new("ctrl-right", WordNext, fd),
        KeyBinding::new("home", LineFirstChar, fd),
        KeyBinding::new("end", LineEnd, fd),
        KeyBinding::new("pagedown", CursorPageDown, fd),
        KeyBinding::new("pageup", CursorPageUp, fd),
        KeyBinding::new("ctrl-home", CursorTop, fd),
        KeyBinding::new("ctrl-end", CursorBottom, fd),
        KeyBinding::new("shift-down", ExtendDown, fd),
        KeyBinding::new("shift-up", ExtendUp, fd),
        KeyBinding::new("shift-pagedown", ExtendPageDown, fd),
        KeyBinding::new("shift-pageup", ExtendPageUp, fd),
        KeyBinding::new("shift-left", SelectLeft, fd),
        KeyBinding::new("shift-right", SelectRight, fd),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, fd),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, fd),
        KeyBinding::new("shift-home", SelectLineStart, fd),
        KeyBinding::new("shift-end", SelectLineEnd, fd),
        KeyBinding::new("ctrl-shift-home", SelectTop, fd),
        KeyBinding::new("ctrl-shift-end", SelectBottom, fd),
        KeyBinding::new("ctrl-a", SelectAll, fd),
        KeyBinding::new("escape", ExitVisual, fd),
        KeyBinding::new("ctrl-down", LineDown, fd),
        KeyBinding::new("ctrl-up", LineUp, fd),
        KeyBinding::new("ctrl-c", CopySelection, fd),
        KeyBinding::new("ctrl-shift-z", ToggleFold, fd),
        KeyBinding::new("ctrl-shift-w", CycleWhitespace, fd),
        KeyBinding::new("ctrl-shift-i", ToggleInline, fd),
        KeyBinding::new("down", SelectDown, tc),
        KeyBinding::new("up", SelectUp, tc),
        KeyBinding::new("left", Collapse, tc),
        KeyBinding::new("right", Expand, tc),
        KeyBinding::new("enter", OpenSelected, tc),
        KeyBinding::new("ctrl-enter", KeepOpen, tc),
        // The comparison scrolls while the file list keeps the focus (yazi's J / K).
        KeyBinding::new("shift-j", ScrollPreviewDown, Some("TreeCompare && !Input")),
        KeyBinding::new("shift-k", ScrollPreviewUp, Some("TreeCompare && !Input")),
        KeyBinding::new("ctrl-down", ScrollPreviewDown, Some("TreeCompare && !Input")),
        KeyBinding::new("ctrl-up", ScrollPreviewUp, Some("TreeCompare && !Input")),
        KeyBinding::new("ctrl-f", FocusFilter, tc),
        KeyBinding::new("ctrl-shift-l", ToggleFlat, tc),
        KeyBinding::new("ctrl-shift-]", ExpandAll, tc),
        KeyBinding::new("ctrl-}", ExpandAll, tc),
        KeyBinding::new("ctrl-shift-[", CollapseAll, tc),
        KeyBinding::new("ctrl-{", CollapseAll, tc),
        KeyBinding::new("ctrl-shift-s", ToggleShowSame, tc),
        KeyBinding::new("alt-shift-down", NextFile, ws),
        KeyBinding::new("ctrl-shift-d", NextFile, ws),
        KeyBinding::new("alt-shift-up", PrevFile, ws),
        KeyBinding::new("ctrl-shift-e", PrevFile, ws),
        KeyBinding::new("f5", Refresh, ws),
        KeyBinding::new("ctrl-r", Refresh, ws),
        KeyBinding::new("ctrl-w", CloseTab, ws),
        KeyBinding::new("ctrl-tab", NextTab, ws),
        KeyBinding::new("ctrl-pagedown", NextTab, ws),
        KeyBinding::new("ctrl-shift-tab", PrevTab, ws),
        KeyBinding::new("ctrl-pageup", PrevTab, ws),
        KeyBinding::new("ctrl-q", Quit, ws),
        KeyBinding::new("ctrl-n", NewComparison, ws),
        KeyBinding::new("ctrl-t", NewComparison, ws),
        KeyBinding::new("ctrl-o", OpenFiles, ws),
        KeyBinding::new("ctrl-shift-o", OpenFolders, ws),
        KeyBinding::new("ctrl-,", OpenSettings, ws),
        KeyBinding::new("ctrl-=", ZoomIn, ws),
        KeyBinding::new("ctrl-+", ZoomIn, ws),
        KeyBinding::new("ctrl-shift-=", ZoomIn, ws),
        KeyBinding::new("ctrl--", ZoomOut, ws),
        KeyBinding::new("ctrl-0", ZoomReset, ws),
        KeyBinding::new("ctrl-b", AddBookmark, ws),
        KeyBinding::new("ctrl-shift-b", ManageBookmarks, ws),
        KeyBinding::new("f1", ShowShortcuts, ws),
        KeyBinding::new("left", MenuLeft, Some("MenuBar")),
        KeyBinding::new("right", MenuRight, Some("MenuBar")),
        KeyBinding::new("ctrl-shift-p", CommandPalette, ws),
        KeyBinding::new("ctrl-shift-a", ShowAnnotations, ws),
        KeyBinding::new("alt-f", OpenMenu(0), ws),
        KeyBinding::new("alt-e", OpenMenu(1), ws),
        KeyBinding::new("alt-v", OpenMenu(2), ws),
        KeyBinding::new("alt-r", OpenMenu(3), ws),
        KeyBinding::new("alt-b", OpenMenu(4), ws),
        KeyBinding::new("alt-h", OpenMenu(5), ws),
        KeyBinding::new("escape", CloseCommandLine, Some("CommandLine > Input")),
        KeyBinding::new("up", CommandHistoryPrev, Some("CommandLine > Input")),
        KeyBinding::new("down", CommandHistoryNext, Some("CommandLine > Input")),
        KeyBinding::new("alt-z", ToggleWrap, ws),
        KeyBinding::new("alt-1", FocusNavigation, ws),
        KeyBinding::new("ctrl-p", GotoFile, ws),
        KeyBinding::new("ctrl-shift-f", FindText, ws),
        KeyBinding::new("ctrl-f", FindText, fd),
        KeyBinding::new("f12", GotoDefinition, fd),
        KeyBinding::new("ctrl-f12", GotoDefinitionInTab, fd),
        KeyBinding::new("ctrl-shift-m", AddAnnotation, fd),
        KeyBinding::new("alt-n", NextAnnotation, fd),
        KeyBinding::new("alt-shift-n", PrevAnnotation, fd),
        KeyBinding::new("f2", NextProblem, fd),
        KeyBinding::new("shift-f2", PrevProblem, fd),
        KeyBinding::new("alt-enter", LineItems, fd),
        KeyBinding::new("ctrl-shift-r", ToggleReviewMode, ws),
        KeyBinding::new("alt-f12", PeekDefinition, fd),
        KeyBinding::new("ctrl-alt-f", ToggleFocusMode, ws),
        KeyBinding::new("space", FocusConfirmNext, Some("FileDiff && focusmode && !Input")),
        KeyBinding::new("enter", OpenExcerpt, Some("FileDiff && buffer && !Input")),
        KeyBinding::new("ctrl-shift-f", SearchChanges, ws),
        KeyBinding::new("p", PinUnit, Some("FileDiff && !vim && !Input")),
        KeyBinding::new("alt-u", NextUnread, fd),
        KeyBinding::new("alt-shift-u", PrevUnread, fd),
        KeyBinding::new("x", ConfirmUnit, Some("FileDiff && !vim && !Input")),
        KeyBinding::new("?", FlagUnclear, Some("FileDiff && !vim && !Input")),
        KeyBinding::new("shift-/", FlagUnclear, Some("FileDiff && !vim && !Input")),
        KeyBinding::new("!", FlagConcern, Some("FileDiff && !vim && !Input")),
        KeyBinding::new("shift-1", FlagConcern, Some("FileDiff && !vim && !Input")),
        KeyBinding::new("alt-.", NextTourStep, ws),
        KeyBinding::new("alt-,", PrevTourStep, ws),
        KeyBinding::new("escape", CloseTour, ws),
        KeyBinding::new("alt-left", JumpBack, fd),
        KeyBinding::new("alt-right", JumpForward, fd),
        KeyBinding::new("f3", FindNext, fd),
        KeyBinding::new("shift-f3", FindPrev, fd),
        KeyBinding::new("escape", FocusList, Some("TreeCompare > Input")),
        KeyBinding::new("escape", CloseFindBar, Some("FindBar > Input")),
    ]);
    bind_vim(cx);
}

/// Vim keys, active while the vim setting is on (the views then add `vim` to their key
/// context) and never while a text field has focus.
fn bind_vim(cx: &mut App) {
    let fd = Some("FileDiff && vim && !Input");
    let tc = Some("TreeCompare && vim && !Input");
    let mut b = vec![
        KeyBinding::new("j", CursorDown, fd),
        KeyBinding::new("down", CursorDown, fd),
        KeyBinding::new("k", CursorUp, fd),
        KeyBinding::new("up", CursorUp, fd),
        KeyBinding::new("ctrl-d", HalfPageDown, fd),
        KeyBinding::new("ctrl-u", HalfPageUp, fd),
        KeyBinding::new("ctrl-f", CursorPageDown, fd),
        KeyBinding::new("pagedown", CursorPageDown, fd),
        KeyBinding::new("ctrl-b", CursorPageUp, fd),
        KeyBinding::new("pageup", CursorPageUp, fd),
        KeyBinding::new("g g", CursorTop, fd),
        KeyBinding::new("shift-g", CursorBottom, fd),
        KeyBinding::new("z z", CenterCursor, fd),
        KeyBinding::new("] c", NextChange, fd),
        KeyBinding::new("[ c", PrevChange, fd),
        KeyBinding::new("z a", ToggleFold, fd),
        KeyBinding::new("shift-v", ToggleVisual, fd),
        KeyBinding::new("v", ToggleVisualChars, fd),
        KeyBinding::new("o", SwapSelectionEnds, Some("FileDiff && vim && visual && !Input")),
        KeyBinding::new("escape", ExitVisual, fd),
        KeyBinding::new("y", Yank, fd),
        KeyBinding::new("y y", Yank, Some("FileDiff && vim && !visual && !Input")),
        KeyBinding::new("h", CursorLeft, fd),
        KeyBinding::new("left", CursorLeft, fd),
        KeyBinding::new("l", CursorRight, fd),
        KeyBinding::new("right", CursorRight, fd),
        KeyBinding::new("0", LineStart, fd),
        KeyBinding::new("^", LineFirstChar, fd),
        KeyBinding::new("shift-6", LineFirstChar, fd),
        KeyBinding::new("$", LineEnd, fd),
        KeyBinding::new("shift-4", LineEnd, fd),
        KeyBinding::new("w", WordNext, fd),
        KeyBinding::new("b", WordPrev, fd),
        KeyBinding::new("e", WordEnd, fd),
        KeyBinding::new("*", SearchWordForward, fd),
        KeyBinding::new("shift-8", SearchWordForward, fd),
        KeyBinding::new("#", SearchWordBackward, fd),
        KeyBinding::new("shift-3", SearchWordBackward, fd),
        KeyBinding::new("?", FindBackward, fd),
        KeyBinding::new("shift-/", FindBackward, fd),
        KeyBinding::new("g d", GotoDefinition, fd),
        KeyBinding::new("g .", LineItems, fd),
        KeyBinding::new("g f", OpenExcerpt, Some("FileDiff && vim && buffer && !Input")),
        KeyBinding::new("p", PinUnit, fd),
        KeyBinding::new("] u", NextUnread, fd),
        KeyBinding::new("[ u", PrevUnread, fd),
        KeyBinding::new("] f", NextFlagged, fd),
        KeyBinding::new("[ f", PrevFlagged, fd),
        KeyBinding::new("x", ConfirmUnit, fd),
        KeyBinding::new("m ?", FlagUnclear, fd),
        KeyBinding::new("m shift-/", FlagUnclear, fd),
        KeyBinding::new("m !", FlagConcern, fd),
        KeyBinding::new("m shift-1", FlagConcern, fd),
        KeyBinding::new("shift-k", LineAnnotations, fd),
        KeyBinding::new("g shift-d", GotoDefinitionInTab, fd),
        KeyBinding::new("g D", GotoDefinitionInTab, fd),
        KeyBinding::new(":", OpenCommandLine, fd),
        KeyBinding::new("shift-;", OpenCommandLine, fd),
        // Ctrl+W starts a window command here; alone it must not close the tab.
        KeyBinding::new("ctrl-w", gpui::NoAction, fd),
        KeyBinding::new("ctrl-o", JumpBack, fd),
        KeyBinding::new("ctrl-i", JumpForward, fd),
        KeyBinding::new("ctrl-w h", PaneLeft, fd),
        KeyBinding::new("ctrl-w l", PaneRight, fd),
        KeyBinding::new("ctrl-w w", PaneNext, fd),
        KeyBinding::new("/", FindForward, fd),
        KeyBinding::new("n", FindNext, fd),
        KeyBinding::new("shift-n", FindPrev, fd),
        KeyBinding::new("j", SelectDown, tc),
        KeyBinding::new("k", SelectUp, tc),
        KeyBinding::new("h", Collapse, tc),
        KeyBinding::new("l", Expand, tc),
        KeyBinding::new("o", OpenSelected, tc),
        KeyBinding::new("g g", SelectFirst, tc),
        KeyBinding::new("shift-g", SelectLast, tc),
        KeyBinding::new("/", FocusFilter, tc),
        KeyBinding::new(":", OpenCommandLine, tc),
        KeyBinding::new("shift-;", OpenCommandLine, tc),
        KeyBinding::new("ctrl-w", gpui::NoAction, tc),
        KeyBinding::new("ctrl-w l", PaneRight, tc),
        KeyBinding::new("ctrl-w w", PaneNext, tc),
        KeyBinding::new("z shift-r", ExpandAll, tc),
        KeyBinding::new("z R", ExpandAll, tc),
        KeyBinding::new("z shift-m", CollapseAll, tc),
        KeyBinding::new("z M", CollapseAll, tc),
        KeyBinding::new("] c", NextFile, tc),
        KeyBinding::new("[ c", PrevFile, tc),
    ];
    // Text objects: `viw`, `va(` … in visual mode, `yiw`, `ya(` … outside it.
    let keys = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let objects = [
        ('w', "w"), ('W', "shift-w"), ('W', "W"), ('b', "b"), ('B', "shift-b"), ('B', "B"),
        ('(', "("), ('(', "shift-9"), (')', ")"), (')', "shift-0"),
        ('[', "["), (']', "]"), ('{', "{"), ('{', "shift-["), ('}', "}"), ('}', "shift-]"),
        ('<', "<"), ('<', "shift-,"), ('>', ">"), ('>', "shift-."),
        ('"', "\""), ('"', "shift-'"), ('\'', "'"), ('`', "`"),
    ];
    let visual = Some("FileDiff && vim && visual && !Input");
    let normal = Some("FileDiff && vim && !visual && !Input");
    for (key, stroke) in objects {
        for (prefix, around) in [("i", false), ("a", true)] {
            b.push(KeyBinding::new(keys(format!("{prefix} {stroke}")), SelectObject { key, around }, visual));
            b.push(KeyBinding::new(keys(format!("y {prefix} {stroke}")), YankObject { key, around }, normal));
        }
    }
    for ctx in [fd, tc] {
        b.push(KeyBinding::new("g t", NextTab, ctx));
        b.push(KeyBinding::new("g shift-t", PrevTab, ctx));
        // Key bindings take static strings; these few are built once at startup.
        for c in 'a'..='z' {
            b.push(KeyBinding::new(keys(format!("m {c}")), SetMark(c), ctx));
            b.push(KeyBinding::new(keys(format!("' {c}")), JumpMark(c), ctx));
            b.push(KeyBinding::new(keys(format!("` {c}")), JumpMark(c), ctx));
        }
    }
    cx.bind_keys(b);
}

/// Shortcut table for the help dialog: (keys, description).
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Alt+↓ / Alt+↑, Ctrl+D / Ctrl+E, F7", "Next / previous change"),
    ("Alt+Shift+↓ / Alt+Shift+↑", "Next / previous changed file"),
    ("↑ ↓ ← → Enter", "Move, collapse, expand, open (file list)"),
    ("↑ ↓ ← →, Home / End, Ctrl+← / →", "Move the cursor (file comparison)"),
    ("Shift+← → ↑ ↓, Shift+Home / End, Shift+Page Up / Down", "Select text (Ctrl+C copies it)"),
    ("Ctrl+Shift+← / →, Ctrl+Shift+Home / End, Ctrl+A", "Select by word, to the start / end, all of the pane"),
    ("Drag, double click, triple click", "Select text, a word, a line (drag in the line numbers: whole lines)"),
    ("Ctrl+↑ / ↓", "Scroll without moving the cursor"),
    ("Ctrl+F", "Filter files"),
    ("Alt+1", "Focus the file list / the comparison"),
    ("F12, Ctrl+click (vim: gd)", "Go to definition"),
    ("Ctrl+F12 (vim: gD), Ctrl+Enter in the list", "Go to definition in a new tab"),
    ("Alt+← / Alt+→ (vim: Ctrl+O / Ctrl+I)", "Back / forward after go to definition"),
    ("Ctrl+Enter, middle click (file list)", "Keep the file open in a tab of its own"),
    ("Ctrl+Enter (Go to file, Find)", "Open the file / the match in a new tab"),
    ("Escape", "Close a dialog"),
    ("Alt+F, Alt+E, Alt+V, Alt+R, Alt+B, Alt+H", "Open the File, Edit, View, Review, Bookmarks, Help menu"),
    ("J / K, Ctrl+↓ / ↑ (file list)", "Scroll the comparison, the file list keeps the focus"),
    ("Middle click (tab)", "Close the tab"),
    ("Drag a tab", "Move the tab"),
    ("Ctrl+Shift+L", "Tree / flat list"),
    ("Ctrl+Shift+] / Ctrl+Shift+[", "Expand / collapse all folders (vim: zR / zM)"),
    ("Ctrl+Shift+S", "Show identical files"),
    ("Ctrl+Shift+Z", "Fold unchanged regions"),
    ("Ctrl+Shift+W", "Cycle whitespace handling"),
    ("Ctrl+Shift+I", "Side by side / inline view"),
    ("Alt+Z", "Wrap long lines"),
    ("Ctrl+P", "Go to file"),
    ("Ctrl+F, F3 / Shift+F3", "Find text, next / previous match"),
    ("Ctrl+C", "Copy the selected text (the cursor line without a selection)"),
    ("Ctrl+B / Ctrl+Shift+B", "Add bookmark / manage bookmarks"),
    ("Ctrl+N, Ctrl+O, Ctrl+Shift+O", "New comparison, open files, open folders"),
    ("Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel", "Zoom in / out / reset"),
    ("Ctrl+,", "Settings"),
    ("F5 / Ctrl+R", "Refresh"),
    ("Ctrl+W, Ctrl+Tab", "Close tab, next tab"),
    ("F1", "This list (type to filter it)"),
    ("Ctrl+Shift+P", "All commands (type to filter)"),
    ("Ctrl+Shift+A", "Annotations of the open comparisons"),
    ("Ctrl+Shift+M", "Annotate the cursor line"),
    ("Click on an empty icon-lane cell, right click", "Add a note; the right-click menu picks the kind"),
    ("Alt+1 … Alt+5 (add-note dialog)", "Note, question, explanation, issue, suggestion"),
    ("Alt+N / Alt+Shift+N", "Next / previous annotation"),
    ("F2 / Shift+F2", "Next / previous problem in the gutter (else any gutter item)"),
    ("Alt+Enter (vim: g.)", "Gutter items of the cursor line: notes, bookmarks"),
    ("vim: K", "The annotations of the cursor line"),
    ("Alt+. / Alt+,", "Next / previous step of a tour; Esc closes it"),
    ("Ctrl+Shift+R", "Review mode on / off for this comparison"),
    ("Alt+F12", "Peek at the definition without leaving the line"),
    ("Ctrl+Alt+F", "Focus mode: only the code; Space confirms the unit and goes to the next unread"),
    ("Ctrl+Shift+F", "Search the changed lines of all files; the hits open as one buffer"),
    ("p", "Pin the unit at the cursor to the pinboard (again: unpin)"),
    ("Enter (vim: gf)", "In a buffer: open the line in its own file"),
    ("Alt+U / Alt+Shift+U (vim: ]u [u)", "Review: next / previous unread line"),
    ("vim: ]f [f", "Review: next / previous flagged line"),
    ("x", "Review: confirm the unit at the cursor (again: take it back)"),
    ("? / ! (vim: m? m!)", "Review: flag the line as unclear / as a concern (again: remove)"),
    ("Ctrl+Q", "Quit"),
    ("Vim mode: j k h l, gg G, Ctrl+D/U", "Move the cursor line, scroll"),
    ("Vim mode: ]c [c, za, zz", "Next / previous change, fold, center"),
    ("Vim mode: v, V, o, y", "Select characters / lines, other end, copy"),
    ("Vim mode: iw aw iW aW, i( a( ib, i[, i{ iB, i<, i\" i' i`", "Text objects in visual mode (vi) again: the enclosing pair), yiw yi( …"),
    ("Vim mode: m{a-z}, '{a-z}", "Set mark, jump to mark"),
    ("Vim mode: w b e, 0 ^ $", "Word and line motions"),
    ("Vim mode: / ?, n N, * #", "Find forward / backward, next / previous, word under cursor"),
    ("Vim mode: gt gT, Ctrl+W h/l/w", "Next / previous tab; file list and panes"),
    ("Vim mode: :", "Command line: :q :wq :w :qa :e! :{line} :tabnew :tabn :tabp :noh :set wrap :help"),
];

