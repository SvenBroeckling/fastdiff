//! Actions and key bindings.

use gpui::{App, KeyBinding, actions};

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
        Quit,
    ]
);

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
    ]);
}
