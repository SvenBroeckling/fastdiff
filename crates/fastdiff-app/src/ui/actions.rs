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
    ]
);

/// Jump to bookmark number `.0` (index into the bookmark list).
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = fastdiff, no_json)]
pub struct OpenBookmark(pub usize);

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
        KeyBinding::new("down", LineDown, fd),
        KeyBinding::new("up", LineUp, fd),
        KeyBinding::new("pagedown", PageDown, fd),
        KeyBinding::new("pageup", PageUp, fd),
        KeyBinding::new("ctrl-home", Top, fd),
        KeyBinding::new("ctrl-end", Bottom, fd),
        KeyBinding::new("ctrl-c", CopySelection, fd),
        KeyBinding::new("ctrl-shift-z", ToggleFold, fd),
        KeyBinding::new("ctrl-shift-w", CycleWhitespace, fd),
        KeyBinding::new("ctrl-shift-i", ToggleInline, fd),
        KeyBinding::new("down", SelectDown, tc),
        KeyBinding::new("up", SelectUp, tc),
        KeyBinding::new("left", Collapse, tc),
        KeyBinding::new("right", Expand, tc),
        KeyBinding::new("enter", OpenSelected, tc),
        KeyBinding::new("ctrl-f", FocusFilter, tc),
        KeyBinding::new("ctrl-shift-l", ToggleFlat, tc),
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
    ]);
}

/// Shortcut table for the help dialog: (keys, description).
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Alt+↓ / Alt+↑, Ctrl+D / Ctrl+E, F7", "Next / previous change"),
    ("Alt+Shift+↓ / Alt+Shift+↑", "Next / previous changed file"),
    ("↑ ↓ ← → Enter", "Move, collapse, expand, open (file list)"),
    ("Ctrl+F", "Filter files"),
    ("Ctrl+Shift+L", "Tree / flat list"),
    ("Ctrl+Shift+S", "Show identical files"),
    ("Ctrl+Shift+Z", "Fold unchanged regions"),
    ("Ctrl+Shift+W", "Cycle whitespace handling"),
    ("Ctrl+Shift+I", "Side by side / inline view"),
    ("Ctrl+C", "Copy selected lines"),
    ("Ctrl+B / Ctrl+Shift+B", "Add bookmark / manage bookmarks"),
    ("Ctrl+N, Ctrl+O, Ctrl+Shift+O", "New comparison, open files, open folders"),
    ("Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel", "Zoom in / out / reset"),
    ("Ctrl+,", "Settings"),
    ("F5 / Ctrl+R", "Refresh"),
    ("Ctrl+W, Ctrl+Tab", "Close tab, next tab"),
    ("Ctrl+Q", "Quit"),
];

