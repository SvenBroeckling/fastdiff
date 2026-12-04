//! The settings dialog. Every change is applied and saved immediately.

use gpui::{App, ParentElement as _, SharedString, Styled as _, Window, div, px};
use gpui_component::{
    ActiveTheme as _,
    WindowExt as _,
    setting::{NumberFieldOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings},
};

use super::state::{self, update_settings};
use crate::config::{CompareBy, Settings as Cfg, ThemeMode, Whitespace};

type Opts = Vec<(SharedString, SharedString)>;

fn opts(pairs: &[(&'static str, &'static str)]) -> Opts {
    pairs.iter().map(|(v, l)| (SharedString::from(*v), SharedString::from(*l))).collect()
}

fn names(list: Vec<String>, default_label: Option<&str>) -> Opts {
    let mut out: Opts = Vec::with_capacity(list.len() + 1);
    if let Some(d) = default_label {
        out.push((SharedString::default(), SharedString::from(d.to_string())));
    }
    out.extend(list.into_iter().map(|n| (SharedString::from(n.clone()), SharedString::from(n))));
    out
}

fn switch(get: fn(&Cfg) -> bool, set: fn(&mut Cfg, bool)) -> SettingField<bool> {
    SettingField::switch(move |cx| get(state::settings(cx)), move |v, cx| update_settings(cx, |s| set(s, v)))
}

fn number(min: f64, max: f64, step: f64, get: fn(&Cfg) -> f64, set: fn(&mut Cfg, f64)) -> SettingField<f64> {
    SettingField::number_input(
        NumberFieldOptions { min, max, step },
        move |cx| get(state::settings(cx)),
        move |v, cx| update_settings(cx, |s| set(s, v)),
    )
}

fn dropdown(options: Opts, get: fn(&Cfg) -> String, set: fn(&mut Cfg, &str)) -> SettingField<SharedString> {
    let scrollable = options.len() > 12;
    let value = move |cx: &App| SharedString::from(get(state::settings(cx)));
    let set_value = move |v: SharedString, cx: &mut App| update_settings(cx, |s| set(s, &v));
    if scrollable {
        SettingField::scrollable_dropdown(options, value, set_value)
    } else {
        SettingField::dropdown(options, value, set_value)
    }
}

fn pages(fonts: &[String], cx: &App) -> Vec<SettingPage> {
    let light = names(state::theme_names(cx, false), None);
    let dark = names(state::theme_names(cx, true), None);
    let ui_fonts = names(fonts.to_vec(), Some("System default"));
    let mono_fonts = ui_fonts.clone();

    let appearance = SettingPage::new("Appearance").groups([
        SettingGroup::new().title("Theme").items([
            SettingItem::new(
                "Mode",
                dropdown(
                    opts(&[("system", "Follow system"), ("light", "Light"), ("dark", "Dark")]),
                    |s| match s.theme_mode {
                        ThemeMode::System => "system",
                        ThemeMode::Light => "light",
                        ThemeMode::Dark => "dark",
                    }
                    .into(),
                    |s, v| {
                        s.theme_mode = match v {
                            "light" => ThemeMode::Light,
                            "dark" => ThemeMode::Dark,
                            _ => ThemeMode::System,
                        }
                    },
                ),
            )
            .description("Light or dark, or whatever the desktop uses."),
            SettingItem::new(
                "Light theme",
                dropdown(light, |s| s.light_theme.clone(), |s, v| s.light_theme = v.into()),
            ),
            SettingItem::new(
                "Dark theme",
                dropdown(dark, |s| s.dark_theme.clone(), |s, v| s.dark_theme = v.into()),
            )
            .description("More themes: put gpui-component theme files into the themes folder of the config directory."),
        ]),
        SettingGroup::new().title("Fonts").items([
            SettingItem::new("Interface font", dropdown(ui_fonts, |s| s.ui_font.clone(), |s, v| s.ui_font = v.into())),
            SettingItem::new(
                "Interface font size",
                number(8.0, 40.0, 1.0, |s| s.ui_font_size as f64, |s, v| s.ui_font_size = v as f32),
            )
            .description("Ctrl+mouse wheel or Ctrl+= / Ctrl+- zoom the interface and the diff together."),
            SettingItem::new("Diff font", dropdown(mono_fonts, |s| s.diff_font.clone(), |s, v| s.diff_font = v.into()))
                .description("A monospace font works best."),
            SettingItem::new(
                "Diff font size",
                number(6.0, 48.0, 1.0, |s| s.diff_font_size as f64, |s, v| s.diff_font_size = v as f32),
            ),
            SettingItem::new(
                "Line height",
                number(100.0, 250.0, 5.0, |s| (s.line_height * 100.0).round() as f64, |s, v| s.line_height = (v / 100.0) as f32),
            )
            .description("Diff row height in percent of the font size."),
        ]),
        SettingGroup::new().title("Window").items([
            SettingItem::new("Translucent background (blur)", switch(|s| s.blur, |s, v| s.blur = v))
                .description("The compositor blurs what is behind the window. Needs a compositor with blur support (KDE, Hyprland, niri with blur enabled, Windows 11); elsewhere the window is only translucent."),
            SettingItem::new(
                "Background opacity",
                number(30.0, 100.0, 5.0, |s| (s.opacity * 100.0).round() as f64, |s, v| s.opacity = (v / 100.0) as f32),
            )
            .description("In percent, used while the translucent background is on."),
        ]),
    ]);

    let files = SettingPage::new("File Comparison").groups([
        SettingGroup::new().title("Defaults for new comparisons").items([
            SettingItem::new(
                "Layout",
                dropdown(
                    opts(&[("side", "Side by side"), ("inline", "Inline")]),
                    |s| if s.inline_view { "inline" } else { "side" }.into(),
                    |s, v| s.inline_view = v == "inline",
                ),
            )
            .description("Two-file comparisons; Ctrl+Shift+I switches in a view."),
            SettingItem::new(
                "Whitespace",
                dropdown(
                    opts(&[
                        ("exact", "Compare exactly"),
                        ("trailing", "Ignore trailing whitespace"),
                        ("change", "Ignore changes in amount"),
                        ("all", "Ignore all whitespace"),
                    ]),
                    |s| match s.whitespace {
                        Whitespace::Exact => "exact",
                        Whitespace::Trailing => "trailing",
                        Whitespace::Change => "change",
                        Whitespace::All => "all",
                    }
                    .into(),
                    |s, v| {
                        s.whitespace = match v {
                            "trailing" => Whitespace::Trailing,
                            "change" => Whitespace::Change,
                            "all" => Whitespace::All,
                            _ => Whitespace::Exact,
                        }
                    },
                ),
            ),
            SettingItem::new("Ignore line endings", switch(|s| s.ignore_eol, |s, v| s.ignore_eol = v)),
            SettingItem::new("Ignore case", switch(|s| s.ignore_case, |s, v| s.ignore_case = v)),
            SettingItem::new("Ignore blank lines", switch(|s| s.ignore_blank_lines, |s, v| s.ignore_blank_lines = v)),
            SettingItem::new("Fold unchanged regions", switch(|s| s.fold_unchanged, |s, v| s.fold_unchanged = v)),
            SettingItem::new(
                "Context lines",
                number(0.0, 100.0, 1.0, |s| s.context_lines as f64, |s, v| s.context_lines = v as u32),
            )
            .description("Unchanged lines kept around each change when folding."),
        ]),
        SettingGroup::new().title("Display").items([
            SettingItem::new("Tab width", number(1.0, 16.0, 1.0, |s| s.tab_width as f64, |s, v| s.tab_width = v as u32)),
            SettingItem::new("Syntax highlighting", switch(|s| s.syntax_highlighting, |s, v| s.syntax_highlighting = v)),
            SettingItem::new(
                "Highlight changes within lines",
                switch(|s| s.inline_highlighting, |s, v| s.inline_highlighting = v),
            ),
            SettingItem::new(
                "Reload changed files",
                switch(|s| s.reload_on_focus, |s, v| s.reload_on_focus = v),
            )
            .description("Check the files when the window gets focus and reload those that changed on disk."),
            SettingItem::new("Wrap long lines", switch(|s| s.wrap_lines, |s, v| s.wrap_lines = v))
                .description("Instead of scrolling sideways. Alt+Z switches in a view."),
            SettingItem::new("Gutter icons", switch(|s| s.gutter_icons, |s, v| s.gutter_icons = v)).description(
                "An icon lane left of the line numbers for notes and bookmarks. Off: the compact gutter, with notes as a thin bar.",
            ),
        ]),
    ]);

    let keyboard = SettingPage::new("Keyboard").groups([SettingGroup::new().title("Vim mode").items([
        SettingItem::new("Vim keys", switch(|s| s.vim_mode, |s, v| s.vim_mode = v)).description(
            "Cursor: h j k l, w b e, 0 ^ $, gg G, Ctrl+D/U, Ctrl+F/B, zz. Changes: ]c [c, za folds. \
             V selects lines, y copies. m{a-z} sets a mark (a bookmark), '{a-z} jumps to it. \
             / and ? find, n N repeat, * # find the word under the cursor. gt gT switch tabs, \
             Ctrl+W h/l panes. In the file list: j k, h l, gg G, o, /.",
        ),
    ])]);

    let folders = SettingPage::new("Folder Comparison").groups([
        SettingGroup::new().title("Comparing").items([
            SettingItem::new(
                "Compare files by",
                dropdown(
                    opts(&[
                        ("content", "Content"),
                        ("size_mtime", "Size and modification time"),
                        ("size", "Size only"),
                    ]),
                    |s| match s.compare_by {
                        CompareBy::Content => "content",
                        CompareBy::SizeMtime => "size_mtime",
                        CompareBy::Size => "size",
                    }
                    .into(),
                    |s, v| {
                        s.compare_by = match v {
                            "size_mtime" => CompareBy::SizeMtime,
                            "size" => CompareBy::Size,
                            _ => CompareBy::Content,
                        }
                    },
                ),
            )
            .description("Git comparisons always use object ids and the index."),
            SettingItem::new("Detect renames", switch(|s| s.detect_renames, |s, v| s.detect_renames = v)),
            SettingItem::new(
                "Ignore line endings and whitespace",
                switch(|s| s.folder_ignore_eol_ws, |s, v| s.folder_ignore_eol_ws = v),
            )
            .description("Files that differ only in line endings or whitespace count as equal."),
            SettingItem::new(
                "Exclude",
                SettingField::input(
                    |cx| SharedString::from(state::settings(cx).exclude.clone()),
                    |v, cx| update_settings(cx, |s| s.exclude = v.to_string()),
                ),
            )
            .description("Glob patterns of file and folder names to skip, separated by spaces."),
        ]),
        SettingGroup::new().title("List").items([
            SettingItem::new("Show identical files", switch(|s| s.show_identical, |s, v| s.show_identical = v)),
            SettingItem::new("Flat list instead of tree", switch(|s| s.flat_list, |s, v| s.flat_list = v)),
        ]),
    ]);

    let mcp = SettingPage::new("MCP Server").groups([
        SettingGroup::new().title("For AI agents").items([
            SettingItem::new("stdio (fastdiff --mcp)", switch(|s| s.mcp_stdio, |s, v| s.mcp_stdio = v)).description(
                "Agents such as Claude Code start and use fastdiff by themselves: claude mcp add fastdiff -- fastdiff --mcp. \
                 They make diffs, open comparisons here and annotate lines. Only your user account can reach it.",
            ),
            SettingItem::new("HTTP server", switch(|s| s.mcp_enabled, |s, v| s.mcp_enabled = v)).description(
                "For clients that speak HTTP: claude mcp add --transport http fastdiff http://ADDRESS/mcp. \
                 There is no login: anyone who can reach the address can use it.",
            ),
            SettingItem::new(
                "Listen address",
                SettingField::input(
                    |cx| SharedString::from(state::settings(cx).mcp_address.clone()),
                    |v, cx| update_settings(cx, |s| s.mcp_address = v.trim().to_string()),
                ),
            )
            .description("host:port for HTTP, for example 127.0.0.1:7457. Use a loopback address unless you trust your network."),
            SettingItem::new(
                "Status",
                SettingField::render(|_, _, cx| div().text_sm().text_color(cx.theme().muted_foreground).child(crate::mcp::status(cx))),
            ),
        ]),
        SettingGroup::new().title("Annotations").items([SettingItem::new(
            "Show annotations",
            switch(|s| s.show_annotations, |s, v| s.show_annotations = v),
        )
        .description("Notes from agents and from you, on lines and in the file list.")]),
    ]);

    vec![appearance, files, folders, keyboard, mcp]
}

pub fn open(window: &mut Window, cx: &mut App) {
    let mut fonts = cx.text_system().all_font_names();
    fonts.retain(|f| !f.starts_with('.'));
    fonts.sort_by_key(|f| f.to_lowercase());
    fonts.dedup();
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title("Settings")
            .w(px(940.0))
            .margin_top(px(48.0))
            .child(
                div()
                    .h(px(620.0))
                    .child(Settings::new("fastdiff-settings").sidebar_width(px(200.0)).pages(pages(&fonts, cx))),
            )
            .footer(
                div()
                    .text_xs()
                    .child(format!("Saved to {}", crate::config::display_path(&crate::config::config_dir().join("settings.json")))),
            )
    });
}
