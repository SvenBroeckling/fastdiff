//! Persistent configuration: settings, bookmarks and recent comparisons.
//!
//! Everything lives in the platform config directory, `$XDG_CONFIG_HOME/fastdiff` on Linux
//! (usually `~/.config/fastdiff`) and `%APPDATA%\fastdiff` on Windows:
//!
//! - `settings.json`: user settings ([`Settings`])
//! - `bookmarks.json`: named bookmarks ([`Bookmark`])
//! - `recent.json`: recently opened comparisons ([`Origin`])
//! - `themes/*.json`: extra color themes (gpui-component theme format)

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FASTDIFF_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("fastdiff")
}

/// `path` with the home directory shown as `~`.
pub fn display_path(path: &Path) -> String {
    match dirs::home_dir().and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

pub fn themes_dir() -> PathBuf {
    config_dir().join("themes")
}

fn load_json<T: DeserializeOwned + Default>(name: &str) -> T {
    let path = config_dir().join(name);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            log::warn!("{}: {e}; using defaults", path.display());
            T::default()
        }),
        Err(_) => T::default(),
    }
}

/// Write atomically (temp file + rename) so a crash never leaves half a file.
fn save_json<T: Serialize>(name: &str, value: &T) {
    let dir = config_dir();
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".{name}.tmp"));
        let mut bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, dir.join(name))
    })();
    if let Err(e) = result {
        log::warn!("cannot save {}: {e}", dir.join(name).display());
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Whitespace {
    #[default]
    Exact,
    Trailing,
    Change,
    All,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CompareBy {
    #[default]
    Content,
    SizeMtime,
    Size,
}

/// Which optional columns the file list of a folder or git comparison shows (the name is
/// always shown). A column also stays away while it is empty for every listed file.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct FileColumns {
    /// ◆ with the number of notes on the file.
    pub notes: bool,
    /// Number of changed files in a folder.
    pub changed: bool,
    /// How much of the change was read (review mode).
    pub coverage: bool,
    /// Added and removed lines (+/−).
    pub lines: bool,
    /// The bar showing the size of the change.
    pub bar: bool,
    /// File sizes, one column per side (folder comparisons).
    pub sizes: bool,
}

impl Default for FileColumns {
    fn default() -> Self {
        Self { notes: true, changed: true, coverage: true, lines: true, bar: true, sizes: true }
    }
}

/// Where the user dragged a floating card (the tour card): its distance in pixels from the
/// right and the top edge of the comparison area.
/// A field missing in a hand-edited file takes its default.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct CardPos {
    pub right: f32,
    pub top: f32,
}

impl CardPos {
    /// The tour card's place until the user moves it.
    pub const TOUR_DEFAULT: CardPos = CardPos { right: 24.0, top: 96.0 };
}

impl Default for CardPos {
    fn default() -> Self {
        Self::TOUR_DEFAULT
    }
}

/// A card's place from the settings file; something that isn't one (a hand-edited file) is
/// left out, and only the card goes back to its default place, not all the settings.
fn lenient_card<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<CardPos>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

pub const DEFAULT_UI_FONT_SIZE: f32 = 15.0;
pub const DEFAULT_DIFF_FONT_SIZE: f32 = 13.0;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    // Appearance
    pub theme_mode: ThemeMode,
    pub light_theme: String,
    pub dark_theme: String,
    /// Empty: the system UI font.
    pub ui_font: String,
    pub ui_font_size: f32,
    /// Empty: the system monospace font.
    pub diff_font: String,
    pub diff_font_size: f32,
    pub line_height: f32,
    /// Translucent window with the compositor blurring what is behind it.
    pub blur: bool,
    /// Background opacity while `blur` is on (0.3 – 1.0).
    pub opacity: f32,

    // File comparison
    /// Inline (unified) instead of side by side for 2-way comparisons.
    pub inline_view: bool,
    pub whitespace: Whitespace,
    pub ignore_eol: bool,
    pub ignore_case: bool,
    pub ignore_blank_lines: bool,
    pub fold_unchanged: bool,
    pub context_lines: u32,
    pub tab_width: u32,
    pub syntax_highlighting: bool,
    pub inline_highlighting: bool,
    pub reload_on_focus: bool,
    /// Soft-wrap long lines instead of scrolling horizontally.
    pub wrap_lines: bool,

    // Keyboard
    /// Vim-style keys: hjkl, gg/G, Ctrl+D/U, ]c/[c, m{a-z} / '{a-z} marks, / search.
    pub vim_mode: bool,

    // Folder comparison
    pub compare_by: CompareBy,
    pub detect_renames: bool,
    pub folder_ignore_eol_ws: bool,
    pub show_identical: bool,
    pub flat_list: bool,
    /// The optional columns of the file list (all comparisons).
    pub file_columns: FileColumns,
    /// Where the tour card was dragged to; None: its default place.
    #[serde(deserialize_with = "lenient_card")]
    pub tour_card: Option<CardPos>,
    /// Glob patterns of names to skip, separated by spaces or commas.
    pub exclude: String,

    // MCP server (for AI agents)
    /// The HTTP transport (off by default: it has no login).
    pub mcp_enabled: bool,
    /// Listen address of the HTTP transport, `host:port`.
    pub mcp_address: String,
    /// Agents can start and use fastdiff with `fastdiff --mcp` (a socket only this user can open).
    pub mcp_stdio: bool,
    /// Show annotations in comparisons and the file list.
    pub show_annotations: bool,
    /// The icon lane left of the line numbers (notes, bookmarks); off: the compact gutter.
    pub gutter_icons: bool,
    /// The explanation of review mode was shown once (it opens the first time review mode is
    /// turned on).
    pub review_intro_seen: bool,
    /// Review mode: draw read changed lines faint.
    pub review_dim_read: bool,
    /// Review report: code excerpts under flags and notes.
    pub report_excerpts: bool,
    /// Review report: leave out agent notes.
    pub report_no_agent_notes: bool,
    /// Review report: only what is still open.
    pub report_open_only: bool,
}


pub const DEFAULT_MCP_ADDRESS: &str = "127.0.0.1:7457";

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            light_theme: "Default Light".into(),
            dark_theme: "Default Dark".into(),
            ui_font: String::new(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            diff_font: String::new(),
            diff_font_size: DEFAULT_DIFF_FONT_SIZE,
            line_height: 1.6,
            blur: false,
            opacity: 0.82,
            inline_view: false,
            whitespace: Whitespace::Exact,
            ignore_eol: false,
            ignore_case: false,
            ignore_blank_lines: false,
            fold_unchanged: false,
            context_lines: 3,
            tab_width: 4,
            syntax_highlighting: true,
            inline_highlighting: true,
            reload_on_focus: true,
            wrap_lines: false,
            vim_mode: false,
            compare_by: CompareBy::Content,
            detect_renames: true,
            folder_ignore_eol_ws: false,
            show_identical: false,
            flat_list: false,
            file_columns: FileColumns::default(),
            tour_card: None,
            exclude: fastdiff_tree::NameFilter::default_patterns().join(" "),
            mcp_enabled: false,
            mcp_stdio: true,
            mcp_address: DEFAULT_MCP_ADDRESS.into(),
            show_annotations: true,
            gutter_icons: true,
            review_intro_seen: false,
            review_dim_read: false,
            report_excerpts: true,
            report_no_agent_notes: false,
            report_open_only: false,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let mut s: Self = load_json("settings.json");
        s.sanitize();
        s
    }

    pub fn save(&self) {
        save_json("settings.json", self);
    }

    /// Clamp values a hand-edited file could put out of range.
    pub fn sanitize(&mut self) {
        self.ui_font_size = self.ui_font_size.clamp(8.0, 40.0);
        self.diff_font_size = self.diff_font_size.clamp(6.0, 48.0);
        self.line_height = self.line_height.clamp(1.0, 2.5);
        self.opacity = self.opacity.clamp(0.3, 1.0);
        self.context_lines = self.context_lines.min(100);
        self.tab_width = self.tab_width.clamp(1, 16);
        // A hand-edited or broken position: the default place.
        if self.tour_card.is_some_and(|p| !(p.right.is_finite() && p.top.is_finite())) {
            self.tour_card = None;
        }
    }

    pub fn exclude_patterns(&self) -> Vec<String> {
        self.exclude
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn diff_options(&self) -> fastdiff_core::DiffOptions {
        use fastdiff_core::WhitespaceMode as W;
        fastdiff_core::DiffOptions {
            whitespace: match self.whitespace {
                Whitespace::Exact => W::Exact,
                Whitespace::Trailing => W::Trailing,
                Whitespace::Change => W::Change,
                Whitespace::All => W::All,
            },
            ignore_eol: self.ignore_eol,
            ignore_case: self.ignore_case,
            ignore_blank_lines: self.ignore_blank_lines,
            ..Default::default()
        }
    }
}

/// What was compared, in a form that can be stored and opened again: the same inputs the
/// command line takes, with existing paths made absolute.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin {
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
}

impl Origin {
    /// Short human-readable description, e.g. `a.txt ↔ b.txt` or `main..feature (fastdiff)`.
    pub fn describe(&self) -> String {
        let name = |s: &str| -> String {
            let p = Path::new(s);
            if p.is_absolute() {
                p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| s.to_string())
            } else {
                s.to_string()
            }
        };
        let repo = self
            .repo
            .as_ref()
            .and_then(|r| r.file_name())
            .map(|n| format!(" ({})", n.to_string_lossy()))
            .unwrap_or_default();
        if self.cached {
            return format!("staged changes{repo}");
        }
        match self.paths.len() {
            0 => format!("uncommitted changes{repo}"),
            1 if Path::new(&self.paths[0]).is_dir() => format!("uncommitted changes ({})", name(&self.paths[0])),
            _ => {
                let all_paths = self.paths.iter().all(|p| Path::new(p).is_absolute());
                let joined = self.paths.iter().map(|p| name(p)).collect::<Vec<_>>().join(" ↔ ");
                if all_paths { joined } else { format!("{joined}{repo}") }
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub id: u64,
    pub name: String,
    pub origin: Origin,
    /// Path of the file inside a directory / git comparison; None for a plain file comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub pane: usize,
    /// 0-based line in `pane`.
    pub line: u32,
    /// Vim mark letter (`m{a-z}`), if the bookmark was set as one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<char>,
}

impl Bookmark {
    pub fn location(&self) -> String {
        let place = match &self.file {
            Some(f) => format!("{f} — {}", self.origin.describe()),
            None => self.origin.describe(),
        };
        format!("{place}, line {}", self.line + 1)
    }

    /// Name as shown in lists: `'a  name` for vim marks.
    pub fn display_name(&self) -> String {
        match self.mark {
            Some(m) => format!("'{m}  {}", self.name),
            None => self.name.clone(),
        }
    }
}

pub fn new_id() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

pub fn load_bookmarks() -> Vec<Bookmark> {
    load_json("bookmarks.json")
}

pub fn save_bookmarks(b: &[Bookmark]) {
    save_json("bookmarks.json", &b);
}

pub const MAX_RECENT: usize = 12;

pub fn load_recent() -> Vec<Origin> {
    load_json("recent.json")
}

pub fn save_recent(r: &[Origin]) {
    save_json("recent.json", &r);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_settings_file_keeps_defaults() {
        let s: Settings = serde_json::from_str(r#"{"dark_theme": "Nord", "tab_width": 99}"#).unwrap();
        assert_eq!(s.dark_theme, "Nord");
        assert_eq!(s.light_theme, "Default Light");
        let mut s = s;
        s.sanitize();
        assert_eq!(s.tab_width, 16);
    }

    #[test]
    fn a_broken_card_place_keeps_the_other_settings() {
        // A missing field takes its default.
        let s: Settings = serde_json::from_str(r#"{"dark_theme": "Nord", "tour_card": {"right": 10}}"#).unwrap();
        assert_eq!((s.dark_theme.as_str(), s.tour_card), ("Nord", Some(CardPos { right: 10.0, top: CardPos::TOUR_DEFAULT.top })));
        // Something that isn't a place: only the card goes back to its default place.
        for broken in [r#""left""#, r#"{"right": "far"}"#, "true", "7"] {
            let json = format!(r#"{{"dark_theme": "Nord", "tour_card": {broken}}}"#);
            let s: Settings = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{broken}: {e}"));
            assert_eq!((s.dark_theme.as_str(), s.tour_card), ("Nord", None), "{broken}");
        }
        // Saved and read again.
        let s = Settings { tour_card: Some(CardPos { right: 1.5, top: 2.0 }), ..Default::default() };
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.tour_card, s.tour_card);
    }

    #[test]
    fn exclude_patterns_split() {
        let s = Settings { exclude: ".git, target  node_modules".into(), ..Default::default() };
        assert_eq!(s.exclude_patterns(), [".git", "target", "node_modules"]);
    }

    #[test]
    fn origin_roundtrip() {
        let o = Origin { paths: vec!["main..feature".into()], repo: Some("/r".into()), cached: false };
        let j = serde_json::to_string(&o).unwrap();
        assert_eq!(j, r#"{"paths":["main..feature"],"repo":"/r"}"#);
        assert_eq!(serde_json::from_str::<Origin>(&j).unwrap(), o);
    }
}
