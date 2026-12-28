# forge-blood

An experimental macOS client for Forge Node written in
[Blood](https://github.com/anomalyco/blood), a pre-alpha systems language with
its own GPU UI package. It speaks the same socket protocol as `apps/ui` and
follows the same rule: the daemon owns every PTY and the only VT engine, and
this client paints the rows it is sent. Its look follows `apps/ui`: the same
layout, measures, icons, themes and shortcuts, read from that client's own files
where they exist as data.

It is a comparison build, not a replacement for `forge-ui`. It is outside
`scripts/dev check`, CI and the release packages.

## Run it

Install Blood (the version is pinned in `package.blood`), then:

```bash
scripts/dev blood check                 # type-check and tests
scripts/dev blood run                   # connect to the daemon at $FORGE_SOCKET or the default socket
scripts/dev blood fixture               # the Rune client's recorded snapshot, no daemon
```

It connects to the daemon that is running. If there is none, it starts one:
`$FORGE_DAEMON_BIN`, a `forge-daemon` beside it, one on `$PATH`, or the installed
app's. It never guesses a checkout's own build, which could migrate the everyday
database. `--no-daemon` turns starting one off. For a scratch daemon run
`scripts/dev daemon` and use the `FORGE_SOCKET` it prints.

`scripts/blood-app [--open]` builds `dist/blood/Forge Node Blood.app` and
`ForgeNodeBlood-<version>.zip`: a release build with this checkout's daemon,
editor and `forgectl`, the Forge icon and the workspace version. It keeps its
data in `~/.forge-node-blood`, never the everyday daemon's, and is unsigned.

## What it lacks

Compared with `apps/ui`:

- **Editor:** only the `dom` surface is painted as lines; a daemon set to `cells` shows
  its editors as terminals.
- **Previews:** no text selection, no AVIF, and pictures in Markdown show as links.
- **App:** no updater and no move of data from the old layout.
- **Platform:** macOS only.

## How it differs

It is written for Blood, not translated from Rust:

- Text is edited in daemon editor sessions (`forge-editor`), as in `apps/ui`: the
  centre paints the windows of lines a session publishes and sends it every key, so
  a draft outlives the window and go to definition is the daemon's.
- `update` changes state and `draw` reads it. Neither does I/O: a daemon request is
  queued as a `Req`, anything else outside the window as an `Errand`.
- A reply is matched against the request that is still wanted, so a late answer
  never lands on another checkout. A reconnection asks reads again and turns a lost
  change into an error; nothing is sent twice.
- Rows are derived when the data changes, and only the visible ones are drawn.
- A question is a `Prompt` value and a form a `DialogKind`. There is one multi-line
  field, one list of agents and one keymap, which the menu bar and hints read.
- `native/forge_mac.m` holds the few things the toolkit does not offer: right click,
  dropped files, the menu bar, and the system's appearance and motion settings.

## Layout

Everything under `src/` is one namespace, `forge`.

| Path | Owns |
|------|------|
| `main`, `app`, `errands` | arguments and the window loop; state and `update`; work outside the window |
| `store`, `model`, `prefs` | what the daemon said, and the preferences it keeps for every client |
| `wire/` | the socket, framing, requests out, MessagePack in, starting a daemon |
| `shell/` | the frame, split panes, sidebar, pop-up menus, menu bar |
| `look/` | controls, measures, icons, themes, motion, the multi-line field |
| `terminal/` | the terminal replica, its painting, input, links |
| `projects/`, `sessions/` | the projects tree; session order and the switcher |
| `files/` | directory tree, search, the view of editor sessions, previews |
| `git/` | changes, diff, commit, comparison, conflicts, opening a pull request |
| `work/` | history, pull requests, processes, project actions |
| `agents/` | profiles, launching, continuing and handing over sessions |
| `review/`, `spec/` | Forge Review; spec runs |
| `settings/`, `dialogs/` | the settings pages and keymap; palette, prompts, forms |
| `bench/` | recorded data and measurements |

`look/theme_data`, `look/glyph_data` and `files/icon_data` are generated from
`apps/ui` by `scripts/generate.ts`; do not edit them.

## Pictures and measurements

Any run accepts `--headless-render out.png --frames N`, `--width` and `--height`
(points), and `--light`. `--settle MS` quits
after that long, and `--act "<area> <words>"` performs a step first:

```bash
target/forge-blood --headless-render out.png --frames 1000000 --settle 1500 --act "show git"
target/forge-blood --fixture target/snapshot.msgpack --bench stream \
    --headless-render /dev/null --frames 1000000
```

`--bench` takes `stream`, `log`, `echo`, `switch`, `type` or `enter` and reports thread CPU time
per change, because a headless frame waits for the GPU to read the picture back.
