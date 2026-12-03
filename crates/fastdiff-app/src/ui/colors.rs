//! Diff color palette, derived from the active theme's light/dark mode.

use fastdiff_core::RowKind;
use gpui::{App, Hsla, hsla};
use gpui_component::ActiveTheme as _;

#[derive(Clone, Copy, Debug)]
pub struct DiffColors {
    pub fg: Hsla,
    pub muted_fg: Hsla,
    pub filler: Hsla,
    pub fold_bg: Hsla,
    pub ignored: Hsla,
    pub add: Hsla,
    pub add_strong: Hsla,
    pub del: Hsla,
    pub del_strong: Hsla,
    pub modi: Hsla,
    pub modi_strong: Hsla,
    pub conflict: Hsla,
    pub conflict_strong: Hsla,
    pub both: Hsla,
    pub accent: Hsla,
    pub selection: Hsla,
    pub border: Hsla,
    pub overview_bg: Hsla,
    pub viewport: Hsla,
}

impl DiffColors {
    /// Diff colors from the active theme's green/red/blue/yellow/magenta, as translucent tints
    /// so they sit on any theme background (and on a translucent window).
    pub fn get(cx: &App) -> Self {
        let theme = cx.theme();
        let dark = theme.mode.is_dark();
        let (weak, strong) = if dark { (0.17, 0.36) } else { (0.16, 0.34) };
        let tint = |c: Hsla, a: f32| Hsla { a, ..c };
        Self {
            fg: theme.foreground,
            muted_fg: theme.muted_foreground,
            filler: if dark { hsla(0., 0., 0.5, 0.07) } else { hsla(0., 0., 0.2, 0.05) },
            fold_bg: tint(theme.muted, if dark { 0.55 } else { 0.7 }),
            ignored: if dark { hsla(0., 0., 0.5, 0.12) } else { hsla(0., 0., 0.4, 0.08) },
            add: tint(theme.green, weak),
            add_strong: tint(theme.green, strong),
            del: tint(theme.red, weak),
            del_strong: tint(theme.red, strong),
            modi: tint(theme.blue, weak),
            modi_strong: tint(theme.blue, strong),
            conflict: tint(theme.yellow, weak + 0.04),
            conflict_strong: tint(theme.yellow, strong + 0.06),
            both: tint(theme.magenta, strong),
            accent: theme.primary,
            selection: theme.selection,
            border: theme.border,
            overview_bg: if dark { hsla(0., 0., 0.5, 0.06) } else { hsla(0., 0., 0.3, 0.05) },
            viewport: if dark { hsla(0., 0., 1.0, 0.10) } else { hsla(0., 0., 0.0, 0.08) },
        }
    }

    /// Background of a pane cell. `present`: the pane has a line in this row.
    /// `pane`/`panes` decide the side coloring for 2-way replace (left red, right green).
    pub fn cell_bg(&self, kind: RowKind, present: bool, pane: usize, panes: usize) -> Option<Hsla> {
        if !present {
            return match kind {
                RowKind::Equal | RowKind::Fold(_) => None,
                _ => Some(self.filler),
            };
        }
        match kind {
            RowKind::Equal | RowKind::Fold(_) => None,
            RowKind::IgnoredDiff => Some(self.ignored),
            RowKind::Insert => Some(self.add),
            RowKind::Delete => Some(self.del),
            RowKind::Replace => Some(if panes == 2 && pane == 0 { self.del } else { self.add }),
            RowKind::LeftChange => Some(if pane == 0 { self.modi } else { self.ignored }),
            RowKind::RightChange => Some(if pane == 2 { self.modi } else { self.ignored }),
            RowKind::BothSame => Some(self.both),
            RowKind::Conflict => Some(self.conflict),
        }
    }

    pub fn strong_for(&self, kind: RowKind, pane: usize, panes: usize) -> Hsla {
        match kind {
            RowKind::Replace if panes == 2 && pane == 0 => self.del_strong,
            RowKind::Replace | RowKind::Insert => self.add_strong,
            RowKind::Delete => self.del_strong,
            RowKind::Conflict => self.conflict_strong,
            _ => self.modi_strong,
        }
    }

    /// Marker color in the overview map and link strip.
    pub fn marker(&self, kind: RowKind) -> Hsla {
        let solid = |c: Hsla| Hsla { a: 0.85, ..c };
        solid(match kind {
            RowKind::Insert => self.add_strong,
            RowKind::Delete => self.del_strong,
            RowKind::Replace | RowKind::LeftChange | RowKind::RightChange => self.modi_strong,
            RowKind::Conflict => self.conflict_strong,
            RowKind::BothSame => self.both,
            RowKind::IgnoredDiff => return self.ignored,
            RowKind::Equal | RowKind::Fold(_) => return self.overview_bg,
        })
    }
}
