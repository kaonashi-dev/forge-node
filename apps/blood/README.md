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

It connects to a running daemon and never starts one. For a scratch daemon run
`scripts/dev daemon` and use the `FORGE_SOCKET` it prints.

## What it lacks

Compared with `apps/ui`: Forge Review, spec runs, project actions, merging and
reviewing pull requests, the conflict view, rendered previews, go to definition,
symbol search, agent profiles, custom themes and accents, density and type size,
rebinding keys, and the Shared files and Stats pages. "Match system" reads the
system's appearance once, at launch.

## Layout

| File | Owns |
|------|------|
| `main.blood` | arguments, the window loop, fonts, clipboard |
| `session_loop.blood`, `conn.blood` | the socket, framing, matching replies to requests, reconnect |
| `proto.blood`, `decode.blood`, `ids.blood` | requests out, MessagePack in |
| `app.blood` | state, messages, `update`; it never does I/O and queues `Req`s instead |
| `store.blood`, `model.blood` | projects, checkouts, sessions, providers, pull requests |
| `grid.blood`, `terminal.blood`, `keys.blood` | the terminal replica, its painting and its input |
| `shell.blood`, `split.blood`, `sidebar.blood`, `menus.blood` | the frame, split panes, the projects rail, pop-up menus |
| `widgets.blood`, `metrics.blood`, `glyphs.blood`, `theme.blood` | shared controls, measures, icons, colours |
| `theme_data.blood`, `glyph_data.blood` | generated from `apps/ui` by `scripts/generate.ts`; do not edit |
| `prefs.blood` | preferences the daemon stores for every client |
| `files*.blood` | directory tree, file viewer and editor, find, folding |
| `git*.blood` | changed files, diff, commit, branch comparison, opening a pull request |
| `work*.blood` | agent history, pull requests, processes |
| `dialogs*.blood` | palette, new agent, worktree, project, rename, settings |
| `fixture.blood`, `bench.blood` | recorded data and measurements |

## Pictures and measurements

Any run accepts `--headless-render out.png --frames N`, `--width` and `--height`
(points), and `--light`. `--settle MS` quits
after that long, and `--act "<area> <words>"` performs a step first:

```bash
target/forge-blood --headless-render out.png --frames 1000000 --settle 1500 --act "show git"
target/forge-blood --fixture target/snapshot.msgpack --bench stream \
    --headless-render /dev/null --frames 1000000
```

`--bench` takes `stream`, `log`, `echo` or `switch` and reports thread CPU time
per change, because a headless frame waits for the GPU to read the picture back.
