// Writes the theme, glyph, file-icon and version tables under `src/` from `assets/*.json` and the
// workspace `Cargo.toml`. `--check` only compares.
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";

const app = dirname(import.meta.dir);
const assets = join(app, "assets");

type Dict = Record<string, string>;
interface ThemeEntry {
  label: string;
  light: boolean;
  palette: Dict & { ansi: string[] };
  editor: Dict & { scopes: Dict };
  chrome: Dict & { hues: string[]; selectTint: number; hueTint: number };
}
interface Accent {
  name: string;
  color: string;
}
interface ThemeFile {
  bases: string[];
  themes: Record<string, ThemeEntry>;
  accents: { dark: Accent[]; light: Accent[] };
  variants: { base: string; color?: { key: string; value: string }; contrast: number; expected: unknown }[];
}

const channels = (hex: string) => [1, 3, 5].map((at) => parseInt(hex.slice(at, at + 2), 16));
const mix = (a: string, b: string, amount: number) =>
  "#" + channels(a).map((v, i) => {
    const weight = Math.floor((amount * 25500 + 50) / 100);
    return Math.floor((v * (255 - weight) + channels(b)[i]! * weight + 127) / 255).toString(16).padStart(2, "0");
  }).join("");
const color = (hex: string) => `rgb(0x${hex.slice(1).toUpperCase()})`;
const list = (hexes: string[]) => `[${hexes.map(color).join(", ")}]`;

function themeLiteral(t: ThemeEntry): string {
  const { palette: p, chrome: k, editor: e } = t;
  const tone = (solid: string, text: string, fg: string, soft = mix(p.bg!, solid, 0.14)) =>
    `Tone { solid: ${color(solid)}, text: ${color(text)}, fg: ${color(fg)}, soft: ${color(soft)} }`;
  const fields: [string, string][] = [
    ["dark", String(!t.light)],
    ...(["rail", "sidebar", "strip", "bg", "surface", "editor", "step"] as const).map((n): [string, string] => [n, color(p[n]!)]),
    ["surface_hi", color(p.surfaceHi!)],
    ["float", color(mix(p.bg!, p.surface!, 0.4))],
    ["border", color(k.border!)], ["border_hi", color(k.borderHi!)], ["border_strong", color(k.borderStrong!)],
    ["hover", color(k.hover!)], ["selected", color(k.selected!)], ["pressed", color(k.pressed!)],
    ["sidebar_hover", color(k.sidebarHover!)], ["text_strong", color(k.textStrong!)], ["text", color(k.fgDefault!)],
    ["muted", color(k.fgMuted!)], ["subtle", color(k.fgSubtle!)], ["focus_ring", color(k.focusRing!)],
    ["accent", tone(p.accent!, k.accentText!, k.accentFg!, k.accentSoft!)], ["accent_hover", color(k.accentHover!)],
    ["danger", tone(p.red!, k.dangerText!, k.dangerFg!, k.dangerSoft!)],
    ["success", tone(p.green!, k.successText!, k.successFg!)],
    ["warning", tone(p.amber!, k.warningText!, k.warningFg!)],
    ["info", tone(p.blue!, k.infoText!, k.infoFg!)],
    ["needs_you", tone(p.needsYou!, k.needsYouText!, k.needsYouFg!, k.needsYouTint!)],
    ["select", `${color(p.accent!)}.with_alpha(${(k.selectTint / 100).toFixed(2)})`],
    ["tab", color(k.tab!)], ["strip_rule", color(k.stripRule!)],
    ["diff_added_bg", color(k.diffAddedBg!)], ["diff_removed_bg", color(k.diffRemovedBg!)],
    ...["Added", "Modified", "Deleted", "Untracked", "Conflict", "Ignored"].map((n): [string, string] => [`git_${n.toLowerCase()}`, color(k[`git${n}`]!)]),
    ["hues", list(k.hues)], ["hue_tint", (k.hueTint / 100).toFixed(2)],
    ["term_bg", color(p.termBg!)], ["term_fg", color(p.termFg!)], ["ansi", list(p.ansi)],
    ["ed_bg", color(e.background!)], ["ed_text", color(e.foreground!)], ["ed_caret", color(e.caret!)],
    ["ed_selection", color(e.selection!)], ["ed_line", color(e.activeLine!)], ["ed_gutter", color(e.gutterForeground!)],
    ["ed_gutter_on", color(e.gutterActiveForeground!)], ["ed_bracket", color(e.matchingBracket!)],
    ["ed_match", color(e.searchMatch!)], ["ed_match_on", color(e.searchMatchSelected!)],
    ["ed_added", color(e.gitAdded!)], ["ed_modified", color(e.gitModified!)], ["ed_deleted", color(e.gitDeleted!)],
    ...Object.entries({
      comment: "comment", keyword: "keyword", control: "controlKeyword", string: "string", number: "number",
      type: "type", function: "function", property: "property", constant: "constant", meta: "meta",
    }).map(([field, scope]): [string, string] => [`syn_${field}`, color(e.scopes[scope]!)]),
  ];
  const lines: string[] = [];
  for (let i = 0; i < fields.length; i += 4) lines.push("        " + fields.slice(i, i + 4).map(([n, v]) => `${n}: ${v}`).join(", "));
  return `Theme {\n${lines.join("\n")}\n    }`;
}

/// As `PALETTE_KEYS` in `look/palette.blood` orders them; the last four may be missing.
const paletteKeys = [
  "bg", "rail", "sidebar", "strip", "surface", "surfaceHi", "editor", "step", "text", "muted", "faint", "accent",
  "needsYou", "needsYouDeep", "green", "red", "amber", "blue", "termBg", "termFg",
  "gitAdded", "gitModified", "gitDeleted", "gitUntracked", "gitConflict", "gitIgnored",
];
const raw = (hex: string) => `0x${hex.slice(1).toUpperCase()}`;
const maybe = (hex: string | undefined) => (hex ? `.Some(${raw(hex)})` : ".None");

function paletteLiteral({ palette: p }: ThemeEntry): string {
  const f = p.finish as unknown as { tab: string; rule: string; hover?: string } | undefined;
  return `Palette {
        named: [${paletteKeys.map((k) => raw(p[k]!)).join(", ")}]
        extra: [${["fgDefault", "fgSubtle", "border", "needsYouText"].map((k) => maybe(p[k])).join(", ")}]
        finish: ${f ? `.Some(Finish { tab: ${raw(f.tab)}, rule: ${raw(f.rule)}, hover: ${maybe(f.hover)} })` : ".None"}
        ansi: [${p.ansi.map(raw).join(", ")}]
    }`;
}

const accents = (name: string, list: Accent[]) =>
  `pub const ${name}: [(str, u32); ${list.length}] = [${list.map((a) => `("${a.name}", ${raw(a.color)})`).join(", ")}]`;

/// The expected result of editing a theme (`variants` in themes.json), for the test that the client agrees.
function variants(file: ThemeFile): string {
  const quoted = (text: string) => JSON.stringify(text).replaceAll("$", "$$");
  const rows = file.variants.map((v) => `    (${quoted(v.base)}, ${quoted(v.color?.key ?? "")}, ${quoted(v.color?.value ?? "")}, ${v.contrast}, ${quoted(JSON.stringify(v.expected))}),`);
  return `namespace forge

// Generated by scripts/generate.ts from assets/themes.json. Do not edit.

/// A built-in theme, the colour that was changed, its new value, the contrast, and the theme that gives.
pub const VARIANTS: [(str, str, str, u64, str); ${rows.length}] = [
${rows.join("\n")}
]
`;
}

function themes(file: ThemeFile): string {
  const fn = (id: string) => `theme_${id.replaceAll("-", "_")}`;
  const rows = file.bases.map((id) => `    ThemeName { id: "${id}", label: "${file.themes[id]!.label}", light: ${file.themes[id]!.light} },`);
  const arms = file.bases.map((id) => `        "${id}" => .Some(${fn(id)}())`);
  const makers = file.bases.map((id) => `priv fn ${fn(id)}() -> Theme {\n    ${themeLiteral(file.themes[id]!)}\n}`);
  const palettes = file.bases.map((id) => `        "${id}" => .Some(${paletteLiteral(file.themes[id]!)})`);
  return `namespace forge

// Generated by scripts/generate.ts from assets/themes.json. Do not edit.

/// The accents on offer for a dark theme and for a light one.
${accents("ACCENTS_DARK", file.accents.dark)}
${accents("ACCENTS_LIGHT", file.accents.light)}

pub const THEMES: [ThemeName; ${rows.length}] = [
${rows.join("\n")}
]

pub fn theme_named(id: str) -> Option<Theme> {
    match id {
${arms.join("\n")}
        _ => .None
    }
}

/// The colours a built-in theme is written in.
pub fn palette_named(id: str) -> Option<Palette> {
    match id {
${palettes.join("\n")}
        _ => .None
    }
}

/// What a person who never chose sees.
pub fn default_theme(dark: bool) -> Theme { if dark { theme_calm_dark() } else { theme_calm_light() } }

${makers.join("\n\n")}
`;
}

type Point = [number, number];
/// A quadratic: start, control, end.
type Quad = [Point, Point, Point];
type Attrs = Record<string, string>;

const mid = (a: Point, b: Point): Point => [(a[0] + b[0]) / 2, (a[1] + b[1]) / 2];
const line = (a: Point, b: Point): Quad => [a, mid(a, b), b];

function cubic(p0: Point, c1: Point, c2: Point, p1: Point): Quad[] {
  const at = (t: number): Point => {
    const u = 1 - t;
    return [0, 1].map((i) => u ** 3 * p0[i]! + 3 * u * u * t * c1[i]! + 3 * u * t * t * c2[i]! + t ** 3 * p1[i]!) as Point;
  };
  const slope = (t: number): Point => {
    const u = 1 - t;
    return [0, 1].map((i) => 3 * u * u * (c1[i]! - p0[i]!) + 6 * u * t * (c2[i]! - c1[i]!) + 3 * t * t * (p1[i]! - c2[i]!)) as Point;
  };
  return [0, 0.5].map((t): Quad => {
    const [a, b, d, m] = [at(t), at(t + 0.5), slope(t), at(t + 0.25)];
    const flat = Math.hypot(d[0], d[1]) < 1e-6;
    return [a, flat ? mid(a, b) : [2 * m[0] - (a[0] + b[0]) / 2, 2 * m[1] - (a[1] + b[1]) / 2], b];
  });
}

/// An SVG elliptical arc, as quads of at most an eighth of a turn.
function arc(from: Point, rx: number, ry: number, large: boolean, sweep: boolean, to: Point): Quad[] {
  if (Math.hypot(to[0] - from[0], to[1] - from[1]) < 1e-9) return [];
  const [dx, dy] = [(from[0] - to[0]) / 2, (from[1] - to[1]) / 2];
  const grow = Math.max(1, Math.sqrt((dx / rx) ** 2 + (dy / ry) ** 2));
  rx *= grow; ry *= grow;
  const under = rx * rx * dy * dy + ry * ry * dx * dx;
  const k = (large === sweep ? -1 : 1) * Math.sqrt(Math.max(0, (rx * rx * ry * ry - under) / under));
  const [cx, cy] = [(k * rx * dy) / ry, (-k * ry * dx) / rx];
  const centre: Point = [cx + (from[0] + to[0]) / 2, cy + (from[1] + to[1]) / 2];
  const start = Math.atan2((dy - cy) / ry, (dx - cx) / rx);
  let turn = Math.atan2((-dy - cy) / ry, (-dx - cx) / rx) - start;
  if (sweep && turn < 0) turn += 2 * Math.PI;
  if (!sweep && turn > 0) turn -= 2 * Math.PI;
  const steps = Math.max(1, Math.ceil(Math.abs(turn) / (Math.PI / 4) - 1e-6));
  const step = turn / steps;
  const spot = (a: number, r = 1): Point => [centre[0] + rx * r * Math.cos(a), centre[1] + ry * r * Math.sin(a)];
  return Array.from({ length: steps }, (_, i): Quad => {
    const a = start + i * step;
    return [spot(a), spot(a + step / 2, 1 / Math.cos(step / 2)), spot(a + step)];
  });
}

/// One list of quads per subpath.
function path(d: string): Quad[][] {
  const subs: Quad[][] = [];
  let [at, start]: Point[] = [[0, 0], [0, 0]];
  for (const [, op, args] of d.matchAll(/([a-zA-Z])([^a-zA-Z]*)/g)) {
    const flagged = op!.toLowerCase() === "a";
    const nums: number[] = [];
    let rest = args!;
    while ((rest = rest.replace(/^[\s,]+/, "")).length > 0) {
      const flag = flagged && [3, 4].includes(nums.length % 7);
      const found = rest.match(flag ? /^[01]/ : /^[+-]?(\d+\.?\d*|\.\d+)(e[+-]?\d+)?/i);
      if (!found) throw new Error(`cannot read "${rest}" in ${d}`);
      nums.push(Number(found[0]));
      rest = rest.slice(found[0].length);
    }
    const rel = op === op!.toLowerCase();
    const pt = (i: number): Point => (rel ? [at[0] + nums[i]!, at[1] + nums[i + 1]!] : [nums[i]!, nums[i + 1]!]);
    const sub = () => subs.at(-1)!;
    const go = (quads: Quad[], to: Point) => { sub().push(...quads); at = to; };
    switch (op!.toUpperCase()) {
      case "M":
        at = start = pt(0);
        subs.push([]);
        for (let i = 2; i < nums.length; i += 2) go([line(at, pt(i))], pt(i));
        break;
      case "L": for (let i = 0; i < nums.length; i += 2) go([line(at, pt(i))], pt(i)); break;
      case "H": for (const x of nums) { const to: Point = [rel ? at[0] + x : x, at[1]]; go([line(at, to)], to); } break;
      case "V": for (const y of nums) { const to: Point = [at[0], rel ? at[1] + y : y]; go([line(at, to)], to); } break;
      case "C": for (let i = 0; i < nums.length; i += 6) go(cubic(at, pt(i), pt(i + 2), pt(i + 4)), pt(i + 4)); break;
      case "S": for (let i = 0; i < nums.length; i += 4) {
        const last = sub().at(-1);
        go(cubic(at, last ? [2 * at[0] - last[1][0], 2 * at[1] - last[1][1]] : at, pt(i), pt(i + 2)), pt(i + 2));
      } break;
      case "A": for (let i = 0; i < nums.length; i += 7) go(arc(at, nums[i]!, nums[i + 1]!, nums[i + 3] === 1, nums[i + 4] === 1, pt(i + 5)), pt(i + 5)); break;
      case "Z":
        if (Math.hypot(at[0] - start[0], at[1] - start[1]) > 1e-6) sub().push(line(at, start));
        at = start;
        break;
      default: throw new Error(`path command ${op} in ${d}`);
    }
  }
  return subs;
}

function shape(tag: string, a: Attrs): Quad[] {
  const n = (key: string) => Number(a[key] ?? 0);
  if (tag === "path") return path(a.d!).flat();
  if (tag === "circle") return path(`M${n("cx") - n("r")} ${n("cy")}a${n("r")} ${n("r")} 0 1 1 ${2 * n("r")} 0a${n("r")} ${n("r")} 0 1 1 ${-2 * n("r")} 0`).flat();
  const [x, y, w, h, r] = [n("x"), n("y"), n("width"), n("height"), n("rx")];
  return path(`M${x + r} ${y}h${w - 2 * r}a${r} ${r} 0 0 1 ${r} ${r}v${h - 2 * r}a${r} ${r} 0 0 1 ${-r} ${r}h${2 * r - w}a${r} ${r} 0 0 1 ${-r} ${-r}v${2 * r - h}a${r} ${r} 0 0 1 ${r} ${-r}`).flat();
}

/// An even-odd fill as triangles: the outline cut into trapezoids at every corner's height.
function fill(d: string): Point[] {
  const edges = path(d).flatMap((sub) => sub.flatMap(([a, c, b]): [Point, Point][] => {
    const m: Point = [(a[0] + 2 * c[0] + b[0]) / 4, (a[1] + 2 * c[1] + b[1]) / 4];
    const straight = Math.hypot(m[0] - (a[0] + b[0]) / 2, m[1] - (a[1] + b[1]) / 2) < 0.12;
    return straight ? [[a, b]] : [[a, m], [m, b]];
  })).filter(([a, b]) => Math.abs(a[1] - b[1]) > 1e-6);
  const cuts = [...new Set(edges.flat().map((p) => +p[1].toFixed(3)))].sort((a, b) => a - b);
  const out: Point[] = [];
  for (let i = 0; i + 1 < cuts.length; i++) {
    const [top, bottom] = [cuts[i]!, cuts[i + 1]!];
    const y = (top + bottom) / 2;
    const x = ([a, b]: [Point, Point], at: number) => a[0] + ((at - a[1]) / (b[1] - a[1])) * (b[0] - a[0]);
    const across = edges.filter(([a, b]) => Math.min(a[1], b[1]) < y && Math.max(a[1], b[1]) > y).sort((p, q) => x(p, y) - x(q, y));
    for (let j = 0; j + 1 < across.length; j += 2) {
      const [l, r] = [across[j]!, across[j + 1]!];
      const [tl, tr, br, bl]: Point[] = [[x(l, top), top], [x(r, top), top], [x(r, bottom), bottom], [x(l, bottom), bottom]];
      out.push(tl!, tr!, br!, tl!, br!, bl!);
    }
  }
  return out;
}

const camel = (name: string) => name.toLowerCase().replace(/(^|_)([a-z])/g, (_, __, c: string) => c.toUpperCase());

interface GlyphFile {
  strokes: { name: string; svg: string }[];
  brands: { name: string; size: number; d: string }[];
}

function glyphs(source: GlyphFile): string {
  const names: string[] = [];
  const at: string[] = [];
  const strokes: number[] = [];
  const fills: number[] = [];
  const add = (name: string, quads: Quad[], tris: Point[]) => {
    names.push(camel(name));
    at.push(`GlyphAt { stroke: ${strokes.length / 6}, strokes: ${quads.length}, corner: ${fills.length / 2}, corners: ${tris.length} }`);
    strokes.push(...quads.flat(2));
    fills.push(...tris.flat());
  };
  for (const { name, svg } of source.strokes) {
    const quads = [...svg.matchAll(/<(path|circle|rect) ([^>]*?)\/>/g)].flatMap(([, tag, attrs]) =>
      shape(tag!, Object.fromEntries([...attrs!.matchAll(/([a-z]+)="([^"]*)"/g)].map(([, k, v]) => [k!, v!]))));
    add(name, quads, []);
  }
  for (const { name, size, d } of source.brands) {
    const tris = fill(d).map(([x, y]): Point => [(x / size) * 16, (y / size) * 16]);
    if (tris.length / 3 > 128) throw new Error(`${name} needs ${tris.length / 3} triangles; a canvas holds 128`);
    add(name, [], tris);
  }
  const wrap = (nums: number[], per: number) => {
    const rows: string[] = [];
    for (let i = 0; i < nums.length; i += per) rows.push("    " + nums.slice(i, i + per).map((n) => (Math.round(n * 1000) / 1000).toFixed(3)).join(", ") + ",");
    return rows.join("\n");
  };
  return `namespace forge

// Generated by scripts/generate.ts from assets/glyphs.json. Do not edit.

@derive(Copy, Eq, Show)
pub enum Glyph {
${names.map((n) => `    ${n}`).join("\n")}
}

pub fn Glyph.at(g: Glyph) -> GlyphAt {
    match g {
${names.map((n, i) => `        .${n} => ${at[i]}`).join("\n")}
    }
}

/// Quadratic strokes on a 16 point grid: start, control, end.
pub const GLYPH_STROKES: [f32; ${strokes.length}] = [
${wrap(strokes, 12)}
]

/// Corners of filled triangles on the same grid.
pub const GLYPH_CORNERS: [f32; ${fills.length}] = [
${wrap(fills, 12)}
]
`;
}

function wrapItems(items: string[]): string {
  const rows: string[] = [];
  let row = "   ";
  for (const item of items) {
    if (row.length + item.length + 2 > 116) { rows.push(row); row = "   "; }
    row += ` ${item},`;
  }
  rows.push(row);
  return rows.join("\n");
}

interface IconFile {
  marks: string[];
  byName: [string, string][];
  byPrefix: [string, string][];
  bySuffix: [string, string][];
  byExtension: [string, string][];
}

// A mark must exist in both colour sets, and every vendored file must be reachable by name.
function checkMarks(marks: string[]) {
  for (const set of ["dark", "light"]) {
    const files = readdirSync(join(assets, "lang", set)).filter((n) => n.endsWith(".svg")).map((n) => n.slice(0, -4)).sort();
    const missing = marks.filter((m) => !files.includes(m));
    const unnamed = files.filter((n) => !marks.includes(n));
    if (missing.length || unnamed.length) throw new Error(`assets/lang/${set}: no file for [${missing}], no mark for [${unnamed}]`);
  }
}

function iconTables(source: IconFile): string {
  const { marks } = source;
  checkMarks(marks);
  const table = (name: keyof IconFile) => {
    const pairs = (source[name] as [string, string][]).map(([key, mark]) => {
      if (!marks.includes(mark)) throw new Error(`${name} names ${mark}, which is not a vendored mark`);
      return `("${key}", "${mark}")`;
    });
    if (pairs.length === 0) throw new Error(`file_icons.json has an empty ${name}`);
    return `[(str, str); ${pairs.length}] = [\n${wrapItems(pairs)}\n]`;
  };
  return `namespace forge

// Generated by scripts/generate.ts from assets/file_icons.json. Do not edit.

/// The vendored marks, sorted: a file's icon is an index into it.
pub const FILE_MARKS: [str; ${marks.length}] = [
${wrapItems(marks.map((m) => `"${m}"`))}
]

/// Whole names. They beat every rule below.
const MARK_BY_NAME: ${table("byName")}

/// Config files whose extension says less than how they start.
const MARK_BY_PREFIX: ${table("byPrefix")}

const MARK_BY_SUFFIX: ${table("bySuffix")}

const MARK_BY_EXTENSION: ${table("byExtension")}
`;
}

function version(): string {
  const cargo = readFileSync(join(app, "../../Cargo.toml"), "utf8");
  const found = cargo.match(/\[workspace\.package\][^[]*?\nversion = "([^"]+)"/);
  if (!found) throw new Error("Cargo.toml has no [workspace.package] version");
  const control = readFileSync(join(app, "../../crates/editor-control/src/lib.rs"), "utf8").match(/pub const CONTROL_VERSION: u16 = (\d+);/);
  if (!control) throw new Error("crates/editor-control has no CONTROL_VERSION");
  return `namespace forge

// Generated by scripts/generate.ts from the workspace Cargo.toml and crates/editor-control. Do not edit.

/// The release this client ships in: the daemon, editor and forgectl beside it share it.
pub const CLIENT_VERSION: str = "${found[1]}"

/// The daemon↔forge-editor control protocol this release ships, shown in About.
pub const EDITOR_CONTROL_VERSION: u64 = ${control[1]}
`;
}

const themeFile = await Bun.file(join(assets, "themes.json")).json() as ThemeFile;
const outputs: [string, string][] = [
  ["look/theme_data.blood", themes(themeFile)],
  ["look/variants_tests.blood", variants(themeFile)],
  ["look/glyph_data.blood", glyphs(await Bun.file(join(assets, "glyphs.json")).json() as GlyphFile)],
  ["files/icon_data.blood", iconTables(await Bun.file(join(assets, "file_icons.json")).json() as IconFile)],
  ["settings/version_data.blood", version()],
];
let stale = false;
for (const [name, text] of outputs) {
  const file = Bun.file(join(app, "src", name));
  const same = (await file.exists()) && (await file.text()) === text;
  if (process.argv.includes("--check")) {
    if (!same) { console.error(`${name} is stale: run bun apps/blood/scripts/generate.ts`); stale = true; }
  } else if (!same) await Bun.write(file, text);
}
process.exit(stale ? 1 : 0);
