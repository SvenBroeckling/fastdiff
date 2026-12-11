//! The application menu (rendered in-window by gpui-component's `AppMenuBar` on Linux and
//! Windows, native on macOS).

use gpui::{App, Menu, MenuItem};
use gpui_component::GlobalState;

use super::actions::*;
use super::state;

/// Bookmarks listed in the menu: with Add, Manage, the separator and More Bookmarks…, the menu
/// stays at 20 entries and does not scroll.
pub(crate) const MENU_BOOKMARKS: usize = 16;

pub fn build(cx: &App) -> Vec<Menu> {
    let s = state::settings(cx);
    let mode = s.theme_mode;
    let blur = s.blur;
    let (wrap, vim) = (s.wrap_lines, s.vim_mode);
    let review_mode = super::review::active_mode(cx);

    let mut recent_items: Vec<MenuItem> = state::recent(cx)
        .iter()
        .enumerate()
        .map(|(i, o)| MenuItem::action(o.describe(), OpenRecent(i)))
        .collect();
    if recent_items.is_empty() {
        recent_items.push(MenuItem::action("No recent comparisons", NewComparison).disabled(true));
    }

    let mut bookmark_items = vec![
        MenuItem::action("Add Bookmark…", AddBookmark),
        MenuItem::action("Manage Bookmarks…", ManageBookmarks),
    ];
    let bookmarks = state::bookmarks(cx);
    if !bookmarks.is_empty() {
        bookmark_items.push(MenuItem::separator());
        bookmark_items.extend(
            bookmarks
                .iter()
                .take(MENU_BOOKMARKS)
                .enumerate()
                .map(|(i, b)| MenuItem::action(b.display_name(), OpenBookmark(i))),
        );
        // The rest are in Manage Bookmarks.
        if bookmarks.len() > MENU_BOOKMARKS {
            bookmark_items.push(MenuItem::action(format!("More Bookmarks ({})…", bookmarks.len() - MENU_BOOKMARKS), ManageBookmarks));
        }
    }

    vec![
        Menu::new("File").items([
            MenuItem::action("New Comparison", NewComparison),
            MenuItem::action("Open Files…", OpenFiles),
            MenuItem::action("Open Folders…", OpenFolders),
            MenuItem::action("Open Git Repository…", OpenRepository),
            MenuItem::submenu(Menu::new("Open Recent").items(recent_items)),
            MenuItem::separator(),
            MenuItem::action("Refresh", Refresh),
            MenuItem::action("Close Tab", CloseTab),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::action("Open Config Folder", OpenConfigFolder),
            MenuItem::separator(),
            MenuItem::action("Quit", Quit),
        ]),
        Menu::new("Edit").items([
            MenuItem::action("Copy", CopySelection),
            MenuItem::action("Select All", SelectAll),
            MenuItem::action("Compare Selection with Clipboard", CompareWithClipboard),
            MenuItem::separator(),
            MenuItem::action("Find…", FindText),
            MenuItem::action("Find Next", FindNext),
            MenuItem::action("Find Previous", FindPrev),
            MenuItem::separator(),
            MenuItem::action("Go to File…", GotoFile),
            MenuItem::action("Go to Definition", GotoDefinition),
            MenuItem::action("Go to Definition in New Tab", GotoDefinitionInTab),
            MenuItem::action("Peek Definition", PeekDefinition),
            MenuItem::action("Back", JumpBack),
            MenuItem::action("Forward", JumpForward),
            MenuItem::action("Filter Files", FocusFilter),
            MenuItem::separator(),
            MenuItem::action("Next Problem", NextProblem),
            MenuItem::action("Previous Problem", PrevProblem),
            MenuItem::separator(),
            MenuItem::action("Vim Mode", ToggleVim).checked(vim),
        ]),
        // At most 20 entries per menu, separators included: a longer menu scrolls.
        Menu::new("View").items([
            MenuItem::action("Command Palette…", CommandPalette),
            MenuItem::separator(),
            MenuItem::action("Next Change", NextChange),
            MenuItem::action("Previous Change", PrevChange),
            MenuItem::action("Next Changed File", NextFile),
            MenuItem::action("Previous Changed File", PrevFile),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::action("Previous Tab", PrevTab),
            MenuItem::separator(),
            MenuItem::action("Side by Side / Inline", ToggleInline),
            MenuItem::action("Fold Unchanged Regions", ToggleFold),
            MenuItem::action("Wrap Long Lines", ToggleWrap).checked(wrap),
            MenuItem::submenu(Menu::new("Ignore").items([
                MenuItem::action("Cycle Whitespace Handling", CycleWhitespace),
                MenuItem::action("Ignore Line Endings", ToggleIgnoreEol),
                MenuItem::action("Ignore Case", ToggleIgnoreCase),
                MenuItem::action("Ignore Blank Lines", ToggleIgnoreBlank),
            ])),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("File List").items([
                MenuItem::action("Tree / Flat List", ToggleFlat),
                MenuItem::action("Expand All Folders", ExpandAll),
                MenuItem::action("Collapse All Folders", CollapseAll),
                MenuItem::action("Show Identical Files", ToggleShowSame),
            ])),
            MenuItem::submenu(Menu::new("Tours").items([
                MenuItem::action("Tours…", ShowTours),
                MenuItem::action("Next Tour Step", NextTourStep),
                MenuItem::action("Previous Tour Step", PrevTourStep),
                MenuItem::action("Close Tour", CloseTour),
            ])),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("Theme").items([
                MenuItem::action("Follow System", ThemeSystem).checked(mode == crate::config::ThemeMode::System),
                MenuItem::action("Light", ThemeLight).checked(mode == crate::config::ThemeMode::Light),
                MenuItem::action("Dark", ThemeDark).checked(mode == crate::config::ThemeMode::Dark),
            ])),
            MenuItem::action("Translucent Window (Blur)", ToggleBlur).checked(blur),
            MenuItem::submenu(Menu::new("Zoom").items([
                MenuItem::action("Zoom In", ZoomIn),
                MenuItem::action("Zoom Out", ZoomOut),
                MenuItem::action("Reset Zoom", ZoomReset),
            ])),
        ]),
        Menu::new("Review").items([
            MenuItem::action("Review Mode", ToggleReviewMode).checked(review_mode),
            MenuItem::action("Focus Mode", ToggleFocusMode).checked(super::review::focus_mode(cx)),
            MenuItem::separator(),
            MenuItem::action("Overview", ShowOverview),
            MenuItem::action("Coverage…", ReviewCoverage),
            MenuItem::action("How Review Works…", ReviewHelp),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("Navigate").items([
                MenuItem::action("Next Unread", NextUnread),
                MenuItem::action("Previous Unread", PrevUnread),
                MenuItem::action("Next Flagged", NextFlagged),
                MenuItem::action("Previous Flagged", PrevFlagged),
                MenuItem::separator(),
                MenuItem::action("Search Changes…", SearchChanges),
                MenuItem::action("Trail…", ShowTrail),
            ])),
            MenuItem::submenu(Menu::new("Mark").items([
                MenuItem::action("Confirm Unit", ConfirmUnit),
                MenuItem::action("Flag as Unclear", FlagUnclear),
                MenuItem::action("Flag as Concern", FlagConcern),
                MenuItem::action("Pin to Pinboard", PinUnit),
            ])),
            MenuItem::submenu(Menu::new("Open Buffer").items([
                MenuItem::action("Unread", OpenUnreadBuffer),
                MenuItem::action("Flagged", OpenFlaggedBuffer),
                MenuItem::action("Findings", OpenFindingsBuffer),
                MenuItem::action("Since Last Round", OpenSinceBuffer),
                MenuItem::action("Pinboard", OpenPinboard),
                MenuItem::action("Symbol at Cursor", OpenSymbolBuffer),
                MenuItem::action("Callers of Symbol at Cursor", OpenCallersBuffer),
            ])),
            // Notes on lines, kept per comparison.
            MenuItem::submenu(Menu::new("Annotations").items([
                MenuItem::action("Annotate Line…", AddAnnotation),
                MenuItem::action("Annotations…", ShowAnnotations),
                MenuItem::action("Next Annotation", NextAnnotation),
                MenuItem::action("Previous Annotation", PrevAnnotation),
                MenuItem::action("Annotations of This Line…", LineAnnotations),
                MenuItem::action("Gutter Items of This Line…", LineItems),
                MenuItem::separator(),
                MenuItem::action("Clear Notes of This Comparison…", ClearComparisonNotes),
                MenuItem::action("Clear Resolved Notes…", ClearResolvedNotes),
                MenuItem::action("Clear Agent Notes…", ClearAgentNotes),
            ])),
            MenuItem::action("Which Commit Changed This Line?", WhichCommit),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("Show").items([
                MenuItem::action("Unread Only", ShowOnly(0)),
                MenuItem::action("Flagged Only", ShowOnly(1)),
                MenuItem::action("Since Last Round", ShowOnly(2)),
                MenuItem::Separator,
                MenuItem::action("Dim Read Lines", ToggleDimRead).checked(s.review_dim_read),
            ])),
            MenuItem::submenu(Menu::new("Reading Order").items(fastdiff_review::order::Order::ALL.iter().enumerate().map(|(i, o)| {
                MenuItem::action(o.label(), SetReadingOrder(i)).checked(super::review::reading_order(cx) == *o)
            }))),
            MenuItem::submenu(Menu::new("Reading Speed").items([
                MenuItem::action("Skim (about 6 lines/s)", SpeedSkim),
                MenuItem::action("Normal (about 2 lines/s)", SpeedNormal),
                MenuItem::action("Careful (about 0.3 lines/s)", SpeedCareful),
            ])),
            MenuItem::separator(),
            MenuItem::action("Finish Round", FinishRound),
            MenuItem::submenu(Menu::new("Report").items([
                MenuItem::action("Save Report…", SaveReviewReport),
                MenuItem::action("Copy Report as Markdown", CopyReviewReport),
            ])),
            // What is stored of the review, and the other stored reviews.
            MenuItem::submenu(Menu::new("Stored Review").items([
                MenuItem::action("Mark Rest as Read", MarkRestRead),
                MenuItem::action("Clear Coverage…", ClearCoverage),
                MenuItem::action("Reset Review Counters…", ResetReviewCounters),
                MenuItem::action("Discard Review…", DiscardReview),
                MenuItem::separator(),
                MenuItem::action("Reviews…", ShowReviews),
            ])),
        ]),
        Menu::new("Bookmarks").items(bookmark_items),
        Menu::new("Help").items([
            MenuItem::action("Keyboard Shortcuts", ShowShortcuts),
            MenuItem::action("About fastdiff", About),
        ]),
    ]
}

/// Publish the menus to the in-window menu bar and the OS.
pub fn install(cx: &mut App) {
    let owned = build(cx).into_iter().map(|m| m.owned()).collect();
    GlobalState::global_mut(cx).set_app_menus(owned);
    cx.set_menus(build(cx));
}
