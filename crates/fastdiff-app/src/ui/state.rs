//! Global application state (settings, bookmarks, recent comparisons) and applying the
//! appearance settings to the theme and windows.

use gpui::{App, BorrowAppContext as _, Global, Pixels, WindowBackgroundAppearance, px};
use gpui_component::{Theme, ThemeRegistry};

use crate::config::{self, Bookmark, Origin, Settings, ThemeMode};

include!(concat!(env!("OUT_DIR"), "/themes.rs"));

pub struct AppState {
    pub settings: Settings,
    pub bookmarks: Vec<Bookmark>,
    pub recent: Vec<Origin>,
    /// Bumped whenever bookmarks or the recent list change (menus are rebuilt then).
    pub lists_version: u64,
    /// Fonts resolved from the system when the settings leave them empty.
    system_fonts: (String, String),
}

impl Global for AppState {}

pub fn init(cx: &mut App) {
    let registry = ThemeRegistry::global_mut(cx);
    for (file, json) in BUNDLED_THEMES {
        if let Err(e) = registry.load_themes_from_str(json) {
            log::warn!("bundled theme {file}: {e}");
        }
    }
    // The user's own themes.
    if let Ok(rd) = std::fs::read_dir(config::themes_dir()) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") {
                match std::fs::read_to_string(&path).map_err(anyhow::Error::from).and_then(|s| {
                    ThemeRegistry::global_mut(cx).load_themes_from_str(&s)
                }) {
                    Ok(()) => {}
                    Err(e) => log::warn!("{}: {e}", path.display()),
                }
            }
        }
    }
    cx.set_global(AppState {
        settings: Settings::load(),
        bookmarks: config::load_bookmarks(),
        recent: config::load_recent(),
        lists_version: 0,
        system_fonts: system_fonts(),
    });
}

pub fn settings(cx: &App) -> &Settings {
    &cx.global::<AppState>().settings
}

/// Change settings, save them and re-apply the appearance.
pub fn update_settings(cx: &mut App, f: impl FnOnce(&mut Settings)) {
    let before = settings(cx).clone();
    cx.update_global::<AppState, _>(|s, _| {
        f(&mut s.settings);
        s.settings.sanitize();
    });
    let after = settings(cx).clone();
    if after == before {
        return;
    }
    after.save();
    // Settings change from event handlers that run inside a window update; windows can only be
    // updated once that is over.
    cx.defer(apply_appearance);
}

pub fn bookmarks(cx: &App) -> &[Bookmark] {
    &cx.global::<AppState>().bookmarks
}

pub fn update_bookmarks(cx: &mut App, f: impl FnOnce(&mut Vec<Bookmark>)) {
    cx.update_global::<AppState, _>(|s, _| {
        f(&mut s.bookmarks);
        s.lists_version += 1;
        config::save_bookmarks(&s.bookmarks);
    });
    cx.refresh_windows();
}

pub fn recent(cx: &App) -> &[Origin] {
    &cx.global::<AppState>().recent
}

pub fn push_recent(cx: &mut App, origin: Origin) {
    cx.update_global::<AppState, _>(|s, _| {
        s.recent.retain(|o| *o != origin);
        s.recent.insert(0, origin);
        s.recent.truncate(config::MAX_RECENT);
        s.lists_version += 1;
        config::save_recent(&s.recent);
    });
}

pub fn lists_version(cx: &App) -> u64 {
    cx.global::<AppState>().lists_version
}

/// Theme names for the light and dark pickers.
pub fn theme_names(cx: &App, dark: bool) -> Vec<String> {
    ThemeRegistry::global(cx)
        .sorted_themes()
        .into_iter()
        .filter(|t| t.mode.is_dark() == dark)
        .map(|t| t.name.to_string())
        .collect()
}

/// Alpha of panels and bars over the translucent window background.
const SURFACE_TINT: f32 = 0.35;

/// Apply theme, fonts, sizes and translucency from the settings to the global theme and all
/// windows.
pub fn apply_appearance(cx: &mut App) {
    let state = cx.global::<AppState>();
    let s = state.settings.clone();
    let (sys_ui, sys_mono) = state.system_fonts.clone();
    let registry = ThemeRegistry::global(cx);
    let pick = |name: &str, dark: bool| {
        registry
            .themes()
            .get(name)
            .filter(|t| t.mode.is_dark() == dark)
            .cloned()
            .unwrap_or_else(|| {
                if dark { registry.default_dark_theme().clone() } else { registry.default_light_theme().clone() }
            })
    };
    let light = pick(&s.light_theme, false);
    let dark = pick(&s.dark_theme, true);
    let mode: gpui_component::ThemeMode = match s.theme_mode {
        ThemeMode::System => cx
            .windows()
            .first()
            .and_then(|w| w.update(cx, |_, window, _| window.appearance()).ok())
            .unwrap_or_else(|| cx.window_appearance())
            .into(),
        ThemeMode::Light => gpui_component::ThemeMode::Light,
        ThemeMode::Dark => gpui_component::ThemeMode::Dark,
    };
    Theme::update(cx, |t| {
        t.light_theme = light;
        t.dark_theme = dark;
    });
    Theme::change(mode, None, cx);
    let opacity = if s.blur { s.opacity } else { 1.0 };
    Theme::update(cx, |t| {
        t.font_family = if s.ui_font.is_empty() { sys_ui.clone() } else { s.ui_font.clone() }.into();
        t.mono_font_family = if s.diff_font.is_empty() { sys_mono.clone() } else { s.diff_font.clone() }.into();
        t.font_size = px(s.ui_font_size);
        t.mono_font_size = px(s.diff_font_size);
        if opacity < 1.0 {
            // Only the window background (painted once, by the root view) carries the opacity.
            // Surfaces drawn on top of it become light tints; at full alpha each of them would
            // stack on the background and the window would end up opaque again.
            let c = &mut t.colors;
            c.background.a *= opacity;
            for color in [
                &mut c.title_bar,
                &mut c.tab_bar,
                &mut c.tab,
                &mut c.sidebar,
                &mut c.list,
                &mut c.list_even,
                &mut c.list_head,
                &mut c.table,
                &mut c.table_even,
                &mut c.table_head,
                &mut c.status_bar,
            ] {
                color.a *= SURFACE_TINT;
            }
            c.tab_active.a *= 0.5;
        }
    });
    let appearance = if s.blur { WindowBackgroundAppearance::Blurred } else { WindowBackgroundAppearance::Opaque };
    let rem = rem_size(&s);
    for w in cx.windows() {
        let _ = w.update(cx, |_, window, _| {
            window.set_background_appearance(appearance);
            window.set_rem_size(rem);
            window.refresh();
        });
    }
}

/// The UI scales with the UI font size: `rem` is what `text_base` and the `rems()` sizes use.
pub fn rem_size(s: &Settings) -> Pixels {
    px(s.ui_font_size)
}

/// Make the UI and diff text bigger or smaller by `steps`; 0 resets both to the defaults.
pub fn zoom(cx: &mut App, steps: i32) {
    update_settings(cx, |s| {
        if steps == 0 {
            s.ui_font_size = config::DEFAULT_UI_FONT_SIZE;
            s.diff_font_size = config::DEFAULT_DIFF_FONT_SIZE;
        } else {
            s.ui_font_size += steps as f32;
            s.diff_font_size += steps as f32;
        }
    });
}

#[cfg(target_os = "windows")]
fn system_fonts() -> (String, String) {
    ("Segoe UI".into(), "Cascadia Mono".into())
}

#[cfg(target_os = "macos")]
fn system_fonts() -> (String, String) {
    (".SystemUIFont".into(), "Menlo".into())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn system_fonts() -> (String, String) {
    let fc = |pattern: &str, fallback: &str| {
        std::process::Command::new("fc-match")
            .args(["-f", "%{family[0]}", pattern])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| fallback.to_string())
    };
    // Prefer the fonts JetBrains IDEs use when they are installed.
    let installed = |family: &str| fc(family, "") == family;
    let ui = ["Inter", "Inter Variable"].into_iter().find(|f| installed(f)).map(str::to_string);
    let mono = ["JetBrains Mono"].into_iter().find(|f| installed(f)).map(str::to_string);
    (
        ui.unwrap_or_else(|| fc("sans-serif", "Noto Sans")),
        mono.unwrap_or_else(|| fc("monospace", "DejaVu Sans Mono")),
    )
}
