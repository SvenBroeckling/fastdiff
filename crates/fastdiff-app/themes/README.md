# Themes

Theme files in the [gpui-component](https://github.com/longbridge/gpui-kit) theme
format: each file is a `ThemeSet` (`name`, `author`, `url`, `themes`), and each
theme has a `name`, a `mode` (`light` or `dark`), UI `colors` and a `highlight`
section with editor colors, status colors and tree-sitter `syntax` styles. They
load with `ThemeRegistry::load_themes_from_str` or a themes directory watched
with `ThemeRegistry::watch_dir`.

## Files from gpui-kit

Copied unchanged from
[longbridge/gpui-kit/themes](https://github.com/longbridge/gpui-kit/tree/main/themes).
Licence: Apache-2.0, Copyright Longbridge. The colour schemes themselves are by
the authors named in each file.

| File | Themes | Palette by |
| --- | --- | --- |
| `adventure.json` | Adventure, Adventure Time | iTerm2-Color-Schemes |
| `alduin.json` | Alduin | Alessandro Yorba |
| `asciinema.json` | Asciinema | asciinema.org |
| `aurora.json` | Aurora Light | Longbridge |
| `ayu.json` | Ayu Light, Ayu Dark | Zed Industries (Ayu) |
| `catppuccin.json` | Catppuccin Latte, Frappe, Macchiato, Mocha | Catppuccin |
| `everforest.json` | Everforest Light, Everforest Dark | sainnhe |
| `fahrenheit.json` | Fahrenheit | iTerm2-Color-Schemes |
| `flexoki.json` | Flexoki Light, Flexoki Dark | kepano |
| `gruvbox.json` | Gruvbox Light, Gruvbox Dark | Pavel Pertsev |
| `harper.json` | Harper | iTerm2-Color-Schemes |
| `hybrid.json` | Hybrid Light, Hybrid Dark | Andrew Wong |
| `jellybeans.json` | Jellybeans | nanotech |
| `kibble.json` | Kibble | iTerm2-Color-Schemes |
| `macos-classic.json` | macOS Classic Light, macOS Classic Dark | huacnlee |
| `mellifluous.json` | Mellifluous Light, Mellifluous Dark | Ramojus Lapinskas |
| `molokai.json` | Molokai Light, Molokai Dark | Tomas Restrepo |
| `solarized.json` | Solarized Light, Solarized Dark | Ethan Schoonover |
| `spaceduck.json` | Spaceduck | Guillermo Rodriguez |
| `tokyonight.json` | Tokyo Night, Tokyo Storm, Tokyo Moon | Folke Lemaitre |
| `twilight.json` | Twilight | MacroMates |

## Files written for fastdiff

These files were written for fastdiff from each theme's published palette. The
palettes belong to their authors and are used under the licences listed below.
The JSON files are licensed like fastdiff itself, MIT OR Apache-2.0 OR GPL-3.0-or-later.

| File | Themes | Palette source | Palette licence |
| --- | --- | --- | --- |
| `dracula.json` | Dracula, Alucard | [Dracula spec](https://draculatheme.com/spec) (Dracula Classic, Alucard Classic), Zeno Rocha | MIT |
| `nord.json` | Nord, Nord Light | [Nord palette](https://www.nordtheme.com/docs/colors-and-palettes), Sven Greb (Arctic Ice Studio) | MIT |
| `one.json` | One Dark, One Light | Atom [one-dark-syntax](https://github.com/atom/atom/tree/master/packages/one-dark-syntax) and [one-light-syntax](https://github.com/atom/atom/tree/master/packages/one-light-syntax), GitHub Inc., checked against [onedark.vim](https://github.com/joshdick/onedark.vim) | MIT |
| `rose-pine.json` | Rosé Pine, Rosé Pine Moon, Rosé Pine Dawn | [rose-pine/palette](https://github.com/rose-pine/palette) (`palette.json`) | MIT |
| `github.json` | GitHub Dark, GitHub Light | [@primer/primitives](https://github.com/primer/primitives) functional `dark` and `light` themes, GitHub Inc. | MIT |
| `kanagawa.json` | Kanagawa Wave, Kanagawa Dragon, Kanagawa Lotus | [kanagawa.nvim](https://github.com/rebelot/kanagawa.nvim) `colors.lua` and `themes.lua`, Tommaso Laurenzi | MIT |
| `monokai.json` | Monokai | Classic Monokai TextMate/Sublime Text theme, Wimer Hazenberg; UI greys from the Monokai theme bundled with VS Code | none published for the classic palette |

### How the palettes were mapped

- Syntax colours follow each theme's own editor port: Dracula's spec, Nord's
  colour guide, Atom One's syntax rules, Rosé Pine's and Kanagawa's Neovim
  highlight groups, Primer's `prettylights` syntax tokens and classic Monokai.
- gpui-component caps `selection.background` at 30 % opacity. Where a theme
  defines an opaque selection colour (Dracula, Alucard, Nord, One, Kanagawa,
  Monokai), the file uses the translucent colour that blends to exactly that
  colour on the theme's background. For Kanagawa Lotus the blend is off by one
  unit in the blue channel.
- Nord has no light syntax palette. Nord Light uses Snow Storm backgrounds and
  Polar Night text. Its Frost and Aurora accents keep their hue and saturation
  but are darkened just enough to reach 4.5:1 contrast on `nord6`.
- Rosé Pine has no green, so foam (its colour for added lines) serves as
  `base.green`. Rosé Pine Dawn's rose is too light for button text, so Dawn's
  buttons use pine.
- `monokai.json` is the original 2006 Monokai, not the commercial Monokai Pro.

## Notes on the format (gpui-component 0.12)

- The parser silently ignores unknown keys. Several upstream files carry keys
  it does not read, such as `panel.background`, `link.foreground` and
  `window_border`.
- A colour value that does not parse silently falls back to the default theme.
- In `highlight`, the parser reads only the status keys `error`, `warning`,
  `info`, `success` and `hint` (each with `.background` and `.border`), plus
  `created`, `modified` and `deleted`. The other Zed status keys
  (`conflict`, `renamed`, `hidden`, `ignored`, `predictive`, `unreachable`,
  `*.background`/`*.border` of created/modified/deleted) are kept for Zed
  compatibility but have no effect.
- The highlighter resolves the 41 names in `HIGHLIGHT_NAMES`
  (`highlighter/registry.rs`), and a dotted name falls back to its first
  segment. The key `comment.doc` is not read: the field is deserialised from
  `comment_doc`, so doc comments use the `comment` style.
