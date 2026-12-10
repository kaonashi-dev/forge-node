# Theming

Forge ships the built-in bases `themes.json` lists under `bases`, plus one
custom slot. The source of truth is `apps/ui/src/theme/themes.json`: each base
carries its `palette` and its derived `chrome` roles, which
`apps/ui/src/theme/roles.rs` reads (and derives with `chrome_colors` only for a
custom theme); `Roles::kit` lays them over a `rune_kit::Kit` and `theme/mod.rs`
caches the result per base. A view never writes a hex value: it reads a `Kit`
colour or metric, or a `Roles` colour.

Default preference: **`calm-dark`**. A `system` preference follows the OS
appearance (`calm-dark` / `calm-light`). A stored preference is kept, so an
existing install stays on the base it chose.

## Bases

| Id | Role |
|----|------|
| `calm-dark` | Default: `#111112` card on a `#0c0c0d` window, `#ededef` text over `#c9c9cf` rows, neutral `#e4e4e7` accent, ember `#f59e4b` |
| `calm-light` | The same roles on a `#f4f4f2` window and `#ffffff` card, neutral `#27272a` accent, `#a04a08` ember |
| `forge-dark` | Warm dark `#1a1918` panels on a `#121211` window, `#ede5d6` text, verdigris `#4fa39b` accent |
| `forge-light` | The same roles on a `#faf8f3` ground, `#29766f` accent |
| `gruvbox-hard` | Gruvbox: `#282828` canvas, `#ebdbb2` text, `#458588` accent |
| `gruvbox` | Warm original Gruvbox medium-contrast surfaces |
| `neutral` | Neutral dark scale with Tokyo Night ANSI |
| `gruvbox-light` | Gruvbox light surfaces |
| `neutral-light` | Neutral light surfaces with violet focus |
| `ocean` | Deep blue surfaces with cyan accents |
| `forest` | Dark green surfaces with sage accents |

## Contract

`themes.json` pins the literal palettes and, beside each one, the `chrome`
block derived from it. `roles::chrome_colors` is the one place that turns a
palette into panel, border, muted and git colours: a custom theme is derived
by it at load, and a base is read as stored. The drift test
(`the_port_derives_what_tokens_ts_emits_for_every_base`) holds every base's
`chrome` equal to `chrome_colors(palette)`, so changing a base's palette means
updating its `chrome` block too; run the Rune gate to see which roles moved.

## Runtime switch

`AppState` holds `ui.theme_base` (a base id, `"system"` or a custom slot) and
the custom document in `ui.custom_theme`. `ui.rs` takes the resolved base's
cached `Kit` each frame and lays the visual preferences over it
(`settings::prefs::apply_kit`); `appearance.rs` owns the picker, the accent,
contrast and import/export, `theme/custom.rs` the custom JSON validation, and
`theme/preview.rs` the live preview Settings › Appearance draws under them. A
switch applies immediately; a refused `SetAppState` keeps the new palette on
screen and shows the error.

**Gruvbox** uses warm gray `#32302f` panels and `#3c3836` raised controls over
the `#282828` canvas, with cream text and a teal accent. Its saved id remains
`gruvbox-hard` so existing preferences continue to select it. Its Git colours
follow the default `groups` mapping in
[motaz-shokry/gruvbox.nvim](https://gitlab.com/motaz-shokry/gruvbox.nvim/-/blob/main/lua/gruvbox/config.lua)
(`gitConflict` uses `git_merge`). Interaction and syntax styles are Forge's.
Filled controls choose a foreground for their fill, falling back to black or
white to reach 4.5:1, including hover and pressed states.

### Two hues, two jobs

The accent carries every primary action, selection, focus ring, active pane and
link. Ember (`needs_you`) marks exactly two things: a session waiting on the
user and an unresolved conflict.

Selection never draws a bar down an edge. A chosen row changes its own ground
(the accent at the base's `selectTint`) and nothing else, so nothing shifts when it is picked; an
attention row takes the same shape in ember with a dot and a 3px halo. A
selected card warms its border and gains an outer ring. A tab is chosen by a
raised chip; the open-files strip keeps an accent underline. The card's tab
strip uses the base's `strip` ground and `strip_rule`, derived in `roles.rs`.

### Semantic foregrounds

- A `Tone`'s `solid` names a fill; its `fg` is the text **on that fill**.
- `accent_text`, `danger_text`, `success_text`, `warning_text`,
  `needs_you_text` and `info_text` (each a `Tone`'s `text`) are readable
  foregrounds on UI surfaces.
- The chrome's `git_*` (`Roles::git`) serve Git labels and file decorations,
  already lifted to read on every chrome ground; the palette's raw git colours
  remain the inputs for diff washes and gutter marks.
- `text_base` (primary), `text_muted` (rows) and `text_faint` (icons) are
  derived from the palette with a 4.5:1 floor across panels, overlays and
  interaction backgrounds. A base may pin overrides in `themes.json`.
- `focus_ring` is opaque and held to 3:1 against those same backgrounds.

These adjustments run when a theme is resolved. Raw palette values and terminal
ANSI colours stay available for export and terminal rendering. The role tests
cover every base; the `variants` fixture in `themes.json` pins custom
derivations at sampled bases, colours and contrast levels.

## Fonts

The window's families are `editor::metrics::SANS` and `MONO_FAMILIES`: Inter
(Rune's embedded font) for the chrome, and the platform's monospaced UI font
(`ui-monospace`, falling back to Inter) for the editor, paths, counts and keys.
The terminal shapes its own cells with Geist Mono (Regular, Bold, Italic),
bundled under `apps/ui/assets/` (SIL OFL) by `terminal/shaping.rs`; a character
Geist Mono lacks falls through per glyph to the system's script fallback, then
symbol faces, then an installed Nerd Font. Prompt icon glyphs (Nerd Font /
powerline codepoints such as U+E718) are **not** bundled — shipping a Nerd Font
patch would roughly 10× the font payload.

Install [JetBrainsMono Nerd Font](https://github.com/ryanoasis/nerd-fonts) (the
Mono variant) on the machine that runs the GUI. The terminal looks for it first
(`PREFERRED_NERD`), then any other monospaced Nerd Font, so its icons fill the
Private Use Area codepoints no system face covers.

## Controls and chrome

Density (`ui.density`: `compact` or `cozy`) changes row heights and the control
ladder. Trim (`ui.trim`) is a finish beside Glass, not a density: it lowers
chrome heights, tightens layout gaps and flattens radius rungs while leaving
row height, grid padding and circles alone. Glass (`ui.glass`, dark only) uses
translucent chrome tokens and Rune's system material. UI font size
(`ui.font_size`, half-pixel steps from 12 to 16) scales the chrome type;
`ui.reduce_motion` removes transitions and spinner motion.

The type scale is Rune's `Kit.ty`: page title, headings, 13px rows/tabs/body,
12px captions, and mono for branches, paths, counts and keys. Space and radii
come from the kit; the shell's row, tab and frame metrics come from
`ChromeMetrics::of(density, trim)` in `settings/prefs.rs`. The editor keeps
`ui.editor.font_size` and line spacing; every terminal and agent shares
`ui.terminal.zoom` (50–200 %).

## Icons

Every mark is Forge's own glyph set on one 16-grid (`apps/ui/src/glyphs.rs`).
Language marks are the file-type icons `file_icons.rs` lists, vendored dark and
light under `apps/ui/assets/lang/` (JetBrains artwork, Apache-2.0; see the
LICENSE there). They keep their own colours because the colour is the
information; a file row picks the set by the base's lightness. Brand marks are
the provider exception.

## How to extend

1. Add the theme to `themes` in `apps/ui/src/theme/themes.json` — `label`,
   `light`, `palette`, `editor` and the `chrome` block `chrome_colors` derives
   from that palette.
2. Add its id to `bases`, in the order the picker shows them.
3. Run `scripts/dev ui check`; the role tests cover every base.

## Custom JSON themes

Settings → Appearance includes a theme selector, accent swatches, editable
accent/background/foreground colours (**Customize colors…**), a 0–100 contrast
slider, and a live preview of a terminal, its sixteen ANSI slots and the
project hues. Colours accept a text field (six-digit hex) or a swatch.
Contrast defaults to 60, preserves those three colours, and adjusts panel
separation and secondary text. A drag previews locally and saves on release.
Choose a built-in theme again to restore its original palette.

**Import** accepts a JSON file; **Copy theme** copies the active theme as JSON.
The document has `name` (1–60 characters), `mode` (`light` or `dark`), and
`palette` with every field from the downloaded theme. Every colour must use
`#RRGGBB`; `ansi` must contain exactly sixteen colours. Files are limited to
16 KiB and checked before reading. Imported colours are validated structurally;
readability depends on the colours you choose.

Edited variants include `adjustments`, containing the unadjusted `palette` and
integer `contrast`, so returning the slider to 60 restores exact colours
without accumulating rounding errors.

One custom palette is retained in `ui.custom_theme`, even when a built-in is
selected. Importing another replaces that slot. The active custom document is
also stored in `ui.theme_base`, so restoring the preference restores its colours
without depending on load order. Invalid saved preferences fall back to the
default.
