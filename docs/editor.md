# Editor

Three crates build the editor:

- `crates/editor-core` is the document model — text, selection, transactions,
  history, versions, search. It owns no terminal, no filesystem and no Forge
  type. Mutations are validated transactions: `Document::apply` enforces
  read-only for user edits; `reload_clean` lets read-only views follow disk
  while refusing unsaved changes. Both enforce the byte budget, versions and undo.
- `crates/editor-cli` builds `forge-editor`, the standalone binary: argument
  parsing, a bounded read, raw mode, key bindings and the viewport.
- `crates/editor-control` owns the independent daemon–editor control wire,
  including integrated buffer reads, saves and DOM view frames.

The integrated editor uses the same engine through a private control channel.
`[editor] surface = "dom"`, the default, paints bounded view frames from a
headless editor; `"cells"` paints its PTY output as a plain terminal. Neither
puts a document engine in the window. The Rune client owns the file explorer and the
editor chrome. Markdown, CSV, SVG and raster previews have a separate read-only
surface (`workbench::preview_kind`); editing text opens a `forge-editor` session.

## Run it

```sh
cargo run -p editor-cli --bin forge-editor -- path/to/file.rs
cargo run -p editor-cli --bin forge-editor -- +42 path/to/file.rs
```

It is standalone by design: no daemon, no GUI, no network and no Node are
needed to open, edit and save a file. `forge-editor --help` prints the contract
(path, `--read-only`, `--line N` or `+N`, `--` before a path that starts with a
dash).

## The integrated route

Opening text for editing runs `forge-editor` as a daemon session. The `cells`
route below uses a PTY; the default `dom` surface runs the same binary headless
(see Two surfaces, one editor).

What happens then:

- `CreateEditorSession { workspace_id, path, line, read_only, autosave }` reads the file
  through `fs-service` — off the core lock, and refused for a directory, a
  binary file or one past the 2 MiB budget — then spawns `forge-editor` under
  the daemon's PTY as a `SessionKind::Editor` session. `[editor] executable`
  names the binary; otherwise it is `forge-editor` on the resolved `PATH`,
  then the binary next to this `forge-daemon` (the package layout). A
  missing binary fails the spawn and never falls back to a shell.
- The buffer travels over a private Unix socket named by `FORGE_EDITOR_CONTROL`,
  not through argv and not through the PTY: `crates/editor-control` owns the
  framing, the version and the message set. `--control <socket>` is what selects
  integrated mode, and in it the editor reads no disk at all — the text arrives
  in `Open`.
- The editor publishes `path`, 1-based `line:column`, dirty and read-only back
  over the same socket. The daemon stores the last one on `Session.editor` and
  broadcasts it through the ordinary `SessionUpdated`, coalesced, so typing does
  not put a broadcast on every keystroke. The pane's chrome reads that state and
  says *state unknown* until the first one lands — it never parses the terminal
  it is painting.
- Input, resize and ANSI output ride the existing terminal pipeline, on a side
  attachment with its own frame channel. The main pane keeps its PTY.
- `Session.editor` is runtime state like `terminal_id`: no column, no migration,
  gone on restart. An editor session is never idle-stopped, whatever the
  thresholds say.

**The idle status row is the pane's, not the TUI's.** Standalone, `forge-editor`
paints an inverted status row — path, `[modified]`, `line:column`, `F1 help` —
along the bottom. Integrated, that row is a second copy of what the pane's
chrome already shows, so the TUI drops it and gives the whole height to the
buffer. A prompt (replace, go-to-line, confirm) and a transient message still take
the last row in both modes (find is the pane's own panel under the daemon, below); only the idle bar and successful save messages are silenced. The pane's
header marks unsaved changes until the daemon confirms the save. Closing a live
editor's tab asks first, because closing stops the process and the draft lives
only there.

**Colour is the grammar's.** `editor_core::Syntax` caches per-line spans and
resumes scanning from the changed line until lexer state and text converge;
a block comment can propagate damage beyond the visible window. The grammar comes from the
extension (`Grammar::for_path`) and an unknown one stays plain — a wrong colour
is worse than none. Past 512 KiB the buffer is shown plain, which is what bounds
the cost rather than merely spreading it. The scopes paint in the ANSI 16, so
the reader's terminal theme is the theme.

**The gutter's marks are the daemon's git, not the editor's.** The editor never
opens the checkout, so `git_service::file_marks` runs on the supervisor thread
(`git diff --unified=0` — the hunk headers alone, so the cost is flat in the
size of the file rather than its diff) and the marks travel as `GitMarks`. Sent
on open and after every save that lands. A git failure is no marks, never a
failed buffer: a gutter is decoration. The mark column is always drawn, marks or
not — one that appeared when git answered would shift every line sideways.
<kbd>Alt</kbd>+<kbd>N</kbd>/<kbd>P</kbd> step *blocks*, because a run of marked
lines is one change to a reader.

**Autosave is the opener's preference, carried across.** It rides `Open` and
`SetEditorAutosave` toggles it live; the daemon holds no opinion about it. The
editor arms a one-second pause on a mutation and the main loop *waits on* that
deadline (`Selector::wait_deadline`) rather than polling for it — a
sleep-and-check loop here is the defect `docs/performance.md` names. The
deadline is re-checked when it fires, so a keystroke in between pushes the pause
out, which is the whole point of waiting for stillness. A read-only buffer never
arms one.

**A save is a request, never a write from the editor.** `Ctrl-S` sends
`SaveRequest` with the buffer text; the daemon writes it through
`fs-service::write_file` at its current authoritative target, conditioned on the revision
*it* last wrote, and answers `Saved { revision }` or `SaveRefused { reason }`.
The editor confirms the snapshot it sent, so a keystroke that lands mid-write
leaves the buffer dirty — which is the truth. A revision mismatch is a refusal,
not an error: an agent wrote the same path and the buffer is intact.

**Confirmed moves retarget metadata, not the buffer.** The daemon coordinates
save and rename with its file-operation mutex outside the core lock, updates the
current save target and conflict paths, and sends `Retarget` on the editor control
channel (`editor_control::CONTROL_VERSION`). The document, undo history, caret
and unsaved edits survive. Activity and retarget snapshots are enqueued in core-lock
order; optional Git decorations and control-socket writes do not hold the
file-operation mutex. Generic external filesystem events cannot establish rename
identity and must not silently reassign a draft to a guessed destination.

`read_only` is enforced **in the daemon**, not only in the editor: it travels in
`Open` as a courtesy, but a read-only session refuses a `SaveRequest` before it
reaches `fs-service`, because a buggy or replaced editor must not be able to
write through a buffer that was opened read-only.

When a save is refused, the daemon keeps the two sides — the draft it would not
write and the bytes that were there instead — behind its own `Mutex`, like
`pull_requests` and for the same reason. `Session.editor.conflict` is the flag
that rides `SessionUpdated`; the documents themselves only travel in the answer
to `GetEditorConflict`, because two buffers on the broadcast channel are exactly
the payload its bound exists to keep off. The `dom` pane then offers three
answers — *keep mine* (`OverwriteEditorBuffer`), *take disk*
(`ReloadEditorBuffer`) and *compare*, a bounded line diff of disk against the
draft drawn in the pane (`editor/conflict.rs`).

A second open of a file that already has a live editor session becomes a
`RevealInEditorSession` on that session — the caret moves in the tab that is
there. A rival editor would be a second process, a second PTY and a second
draft of one file. Switching to another tab leaves the process running; closing
the editor's tab stops it.

### Disk and checkout synchronization

Native file watches and measured checkout changes invalidate live editor buffers,
including inactive tabs. Installing new watch interests reconciles those paths;
reconnecting reconciles the watched surface. Each editor retains one refresh flag
and one pending disk snapshot, so a full command queue or a write during a reload
leaves refresh debt rather than dropping the update. Reads use `fs-service` outside
the core lock and file-operation coordination never includes control-socket writes.
Unchanged revisions do not send document contents or rebuild syntax.

`DiskChanged` is separate from the explicit, destructive `Reload`. The editor
checks its own buffer on its serialized input thread, not the daemon's coalesced
dirty bit. Clean buffers apply one UTF-8-safe replacement between the shared prefix
and suffix, preserving undo and mapping selections into unchanged text. Dirty
buffers keep their draft, suspend autosave and expose the existing disk/mine
conflict actions. A save still in flight postpones reconciliation. Replies are
correlated and a path that moved invalidates the old observation.

A confirmed missing file closes a clean editor process and its Code tab. Unsaved
buffers remain open with a deletion notice; *keep mine* can recreate the file,
while *take disk* discards the draft and closes it. Read failures, binary files
and oversized files are not deletion evidence.
Deleting a folder uses the same path for every editor below it.

This adapts Zed's separation of file identity, disk state and buffer state in
[`LocalBufferStore::local_worktree_entry_changed`](https://github.com/zed-industries/zed/blob/main/crates/project/src/buffer_store.rs)
and [`Buffer::file_updated` / `reload_impl`](https://github.com/zed-industries/zed/blob/main/crates/language/src/buffer.rs).
Zed marks deleted buffers rather than necessarily closing them; Forge closes only
clean missing buffers. Forge uses a bounded prefix/suffix splice, not Zed's full
asynchronous text diff or CRDT representation.

**An editor is a file tab.** One `SessionKind::Editor` session per open file
lives in the daemon, and the GUI lists it in its checkout's tab strip after the
shells (`rows_in_strip`), where the editor pane takes the place of the terminal
pane. ⌥⌘←/→ step between the strip's editors (`step_code_view`), and ⇧⌘T
reopens the last file closed in that checkout. A definition jump into another
file shows that file's tab (`EditorFocusRequested`).


## Two surfaces, one editor

`[editor] surface` decides what an integrated session presents. Both surfaces
use the same document and daemon-owned save path; their presentation routes
are described below. The daemon reads `editor.surface` only when it starts:
`ReloadConfig` names it and keeps the running value until a restart.

- `cells` is everything above: the TUI under the daemon's PTY, painted by the
  GUI as a passive cell grid. The Rune client treats it as a terminal like any
  other: the editor's ⌘ chords, its find panel and its chrome are wired to
  `dom` only. A mouse report carries Control and Alt, and ⌘ as Control, so
  Ctrl- or ⌘-click still asks for a definition.
- `dom` (the default) spawns the same binary with `--headless`. It never enters raw mode and
  never writes a byte of ANSI; the PTY it is still born under carries nothing,
  and stays only because that is how every session is spawned and reaped.

What changes is the *sink*, not the editor. The same `App`, the same key table,
the same `editor-core` document and the same save-as-a-request. `render::draw`
is simply never called, and after each input burst the host publishes a window
of lines instead:

- `EditorMessage::ViewFrame` carries `[first_line, first_line + rows.len())` —
  text split into scoped spans, the caret, every selected range, the extra
  carets, folds and the decorations inside that window. Never the file: a
  ten-thousand-line buffer costs one window, which measures about 19 KB of Rust
  with its colouring. A row's gutter (git mark, diagnostic level, fold arrow)
  travels *on the row*, because a mark list arriving on its own would point at
  lines that had already moved.
- `DaemonMessage::SetView` is the surface saying which lines it has mounted,
  overscan included. It owns its scroll container, so scrolling away from the
  caret is something a person is allowed to do; the caret pulls the window back
  only when a key moves it.
- `DaemonMessage::Input` is a named key, committed text, a pointer in document
  coordinates or a wheel — batched, because there is no PTY to encode an escape
  sequence for and a key repeat is one message rather than one per repeat.

Every column on this wire is a UTF-16 code unit, in both directions, including
the one a click reports. The host converts to display cells in the single place
that knows a tab is four of them; a pointer that reported cells instead would be
a second convention living beside the first, which is how a caret ends up one
cell left of where it was clicked next to a wide character.

The decoration cache is an input to a window, and the TUI happens to fill it
inside `take_frame`. `App::prepare_view` is what the headless host calls for the
same reason, and without it a DOM surface shows no find hits and no bracket
match at all. An open prompt travels on `EditorState::status` rather than on a
status row nobody paints, built by the one `App::prompt_line` the TUI also uses.

Costs are clamped while the frame is built, never after it is encoded. The
per-row caps bound one pathological line; `VIEW_ROW_BUDGET` is what bounds a
frame, and a window that hits it arrives shorter with `clipped` set rather than
arriving as a refusal.

The daemon converts at the socket (`daemon::editor_wire`) and broadcasts
`DaemonEvent::EditorFrame`. A frame is runtime state like a `TerminalDelta`: no
column, no migration, and nothing on the session. Its rows ship behind an `Arc`,
so a second client costs a refcount and not a copy of the window.

`doc_version` changes on every edit, so it cannot say which rows changed. The
daemon stamps each row with `fingerprint`, a hash of everything the row paints
masked to 53 bits so JavaScript reads it exactly. A surface that has already
built a row with the same line and fingerprint can keep it. Folds are a window
property too: `hidden_lines` is what every fold in the document removes from the
scrolled height, including folds outside the window, and `hidden_above` is what
folds above `first_line` remove. `EditorInputEvent::ToggleFold { line }` folds
or unfolds the block a gutter marker heads, the same as a click on it in the TUI.

The Rune client mounts `editor::view::pane` instead of the terminal pane,
chosen from `HelloAck::editor_surface` — the daemon's word, taken at the
handshake, because the Code region has to know which pane to build before an
editor session exists. Rows are painted from the daemon's windows of lines;
`document_line` maps a visual row back to the document, folds included. The
caret is one element positioned from the row's measured columns: a column is a
UTF-16 offset, and the editor's own metrics are what turn it into points.

Accessibility is the pane, not a hidden mirror: `role="document"` carries the
window's text as its value and the caret's line and column in its description.
Keys go to the pane's own `on_key`; there is no hidden text field and no second
input path.

## Keys

| Key | Action |
| --- | --- |
| arrows, Home/End, PageUp/PageDown | move; hold Shift to select |
| Ctrl or Alt + arrows | move by word |
| printable characters, Enter, Tab | insert; Tab advances to the next stop of the buffer's own indent unit |
| Backspace, Delete | grapheme-aware deletion; Alt-Backspace deletes a word |
| Alt-/, Ctrl-/ (Ctrl-_ in a legacy terminal), ⌘/ or ⇧⌘/ | toggle line comments for the selection or current line (Rust, C-like and Prisma use `//`; Python, shell, keyed, HCL, Nix, Dockerfile and HTTP files use `#`; SQL uses `--`; JSON, Markdown, HTML and CSS have no line comment to toggle) |
| Ctrl-S | save (exclusive temp file in the same directory, then rename) |
| Ctrl-Z / Ctrl-Y | undo / redo |
| Ctrl-C / Ctrl-X / Ctrl-V | copy / cut / paste through an internal register |
| Ctrl-A / Ctrl-L / Ctrl-K | select all / select line / delete line |
| Ctrl-D | select the next occurrence, keeping the carets already placed |
| Alt-L | select every occurrence at once (capped at 64 carets, nearest the caret first) |
| Alt-Up / Alt-Down | add a caret on the line above / below |
| Alt-click / Alt-drag | add a caret / a column of them |
| Ctrl-F, Ctrl-N (or F3), Ctrl-B (or Shift-F3) | find, next match, previous match |
| Ctrl-T / Ctrl-W / Ctrl-E | toggle match case / whole word / regular expression |
| Ctrl-P | toggle closing brackets as you type |
| Ctrl-Space | complete from the buffer's own words; Up/Down choose, Enter accepts |
| Alt-I / Alt-W | show whitespace / wrap long lines |
| F12 / Alt-D | go to the definition of the name at the caret (⌘B in the GUI) |
| Alt-O | go back to where the last definition jump started (⌃- in the GUI) |
| Alt-Enter | what the change on this line replaced |
| Alt-C | run the configured checker and mark what it found |
| Ctrl-R | replace (Tab switches field, **Enter** replaces this match, **Ctrl-R** replaces the rest) |
| Ctrl-G | go to line |
| Alt-N / Alt-P | next / previous changed block (Ctrl-N and Ctrl-B are the find bar's) |
| Alt-F / Alt-Shift-F | fold the block at the caret / unfold everything |
| Ctrl-Q | close; unsaved changes ask save / discard / cancel |
| F1 | key help |
| bracketed paste | inserts the pasted text as one undo step |

`Ctrl-C` copies rather than quitting, and `Esc` closes a prompt without
touching the document — it also takes the find marks with it while keeping the
pattern, so `Ctrl-N` still steps through what was being looked for.

**Find works as you type.** Each character re-searches from where the bar was
opened, so narrowing a query lands on the same match instead of walking forward
one hit per keystroke; Enter steps to the next. Every hit in view is underlined,
not just the one the caret is on, and the status says `pattern: 3/41` — counted
at the gesture and never on a caret move, which would be a document scan on the
movement rung. That row is the standalone editor's.

**Under the daemon, find is a GUI panel.** `Ctrl-F` opens a panel over the top
right of the pane — a field, `3 of 12`, case / whole-word / regex toggles,
previous, next and close — instead of the row. The editor still owns the query,
the search and the marks: the panel sends `EditorFind` (`DaemonMessage::Find` on
the control channel) and renders the `find` the editor reports on its state. The
count is capped at 5 000 and recounted only when the query or the document
version changes, never per frame; `focus` is bumped on every open gesture so a
second `Ctrl-F` puts the caret back in the field. Escape in either place closes
it and keeps the pattern. With the bar closed,
a short single-line selection underlines its *other* occurrences
(`highlightSelectionMatches`), and that lookup stays literal even when find is
in regex mode: a selected `a.c` means `a.c`.

**Type size is a shell preference, not an editor key.** ⌘=/⌘-/⌘0 (Ctrl on
Linux) step `ui.editor.font_size` while an editor has the keyboard; they never
reach the editor as keys. The same chords zoom terminals and agents
(`ui.terminal.zoom`) everywhere else — the two sizes do not move together.

**Option composes, so the pane reads the key under it.** macOS turns ⌥C into
`ç`; the editor's Alt chords (Alt-C, Alt-D, Alt-F, Alt-I, Alt-L, Alt-N, Alt-O,
Alt-P, Alt-W) are recognized by the key's unmodified character
(`Tx::key_base`) when Option composed something other than ASCII. Every other
⌥ character is text: a Spanish layout types `@` with ⌥2 and a German one with
⌥L, and an Alt chord the editor does not bind would drop it.

**On a Mac the platform chords reach the editor.** `editor/mod.rs`
(`command_chord`) maps ⌘S/C/X, ⌘A, ⌘Z, ⇧⌘Z, ⌘F, ⌘G, ⇧⌘G, ⌥⌘F and ⌥⌘L onto the
editor's own keys. The editor context of `keymap.rs` adds ⌘B, ⌃-, ⌘/, the zoom
chords and Zed's multi-caret chords — ⌘D is the next occurrence (Ctrl-D) and
⇧⌘L every occurrence (Alt-L) while an editor has the keyboard; elsewhere ⌘D
still splits the pane and ⌘B toggles the sidebar. Those are rebindable in
Settings › Keyboard (`ui.keymap`). ⌘G is
find-next and ⇧⌘G is find-previous, not "go to line" — a Mac user pressing them
after a search wants the next or previous match — so go-to-line is ⌥⌘L. The
editor recognizes Alt-/ by the `/` character or the physical Slash key, because
Option can produce `÷` on macOS, and sends Ctrl-_ to toggle comments without
inserting that character. The native pane's Edit → Copy and right-click
**Copy** send the same Ctrl-C to the editor, which owns the selection even when
it extends beyond the visible rows. Dismissing the context menu returns keyboard
focus to the editor.

⌘V is not a key-table chord. Rune intercepts it before the editor sees it and
calls the window root's `on_paste`; `AppState::paste` sends the text to the
active surface — an editor input event, or the terminal's paste path. The
context menu's **Paste** reads the clipboard through `tx.read_clipboard`, so it
never depends on the focus proxy. `--read-only` refuses every edit at the
transaction entry and says so instead of silently dropping keys.

**The mouse moves the caret.** A left click places the caret; a second click on
the same cell selects the identifier under it (`PayinEvents` is one selection,
a dot is a boundary) and a third selects the line, terminator included. A drag
after either grows by that same unit. A Shift-click extends the selection to
the click; a left drag selects; an Alt-click adds a caret and an Alt-drag makes
a column of them; a click on the gutter's fold marker folds that block; a click
on the overview ruler jumps to the line it stands for; the wheel scrolls the
viewport — on the cell surface the caret follows only when the scroll would push
it off screen, and scrolling the DOM surface never moves it. Command-click and Ctrl-click ask where the
identifier under the pointer is declared, the same request as F12. The cell
surface reports Command as Control, because an SGR mouse report has no Command
bit. The editor turns on mouse capture on entry
(`EnableMouseCapture`), so a real terminal reports the events and the `cells`
pane forwards them as the same SGR reports the main terminal sends — the editor reads
the mouse itself either way. Out of scope for now: middle-click paste, and a
native right-click menu (the editor pane draws its own context menu,
`menus::Target::Editor`).

## What the core guarantees

- **Byte-exact round trip.** The buffer holds the file's bytes, terminators
  included, so a mixed LF/CRLF file, a BOM and a missing final newline all
  survive. A new line takes the terminator the current line already uses.
- **A fold is indentation, not a grammar.** A region is a line and everything
  indented under it — the one rule that is right for Rust, TypeScript, Python,
  YAML and Markdown at once, and a fold that disagreed with the brace a person
  can see would be worse than none. A blank line belongs to the block around it
  rather than ending one. Folded lines take *no rows*, so the viewport walk
  steps over them and the row under a folded block is the line after it; a caret
  inside what just folded moves to the header, and a fold whose block an edit
  destroyed is dropped rather than left hiding rows.
- **The overview ruler is a column, not a GUI strip.** The editor is
  where the marks, the matches and the caret already are, and the GUI has none
  of them — a DOM ruler would mean broadcasting every
  changed line of the file on a channel that exists for a caret position. So it
  is the rightmost cell of the grid, one bucket per row, strongest signal
  winning: caret over match over change. It costs exactly one column, appears
  only at 40 cells or wider, and a click on it jumps to the line that bucket
  stands for. The search half is a capped document scan that runs only while the
  find bar is open.
- **Carets are a set, and a set with rules.** A selection is one or more
  cursors, sorted, never overlapping, one of them primary — the one the status
  line reports and the viewport follows. Two that touch are merged the moment
  one is added, because two carets in the same place have no defined result for
  an edit and the transaction carrying them would be rejected as overlapping.
  There is a hard cap of 64: `Ctrl-D` through ten thousand matches is a gesture
  with a reasonable intent and an unreasonable result, and the ones nearest the
  primary are the ones being worked on. A plain arrow key collapses back to one,
  the way CodeMirror does, because keeping them would need a rule per direction
  for what the others do; Escape collapses before it does anything else.
- **A multi-caret edit is one transaction.** Every caret gets the same text in
  the same transaction, and each one lands past *its own* insertion rather than
  past the ones above it. So one gesture is one history entry, and Ctrl-Z puts
  back all of it — with the carets it was made with.
- **Transactional mutations.** Typing, paste, replace-all and an automatic reload
  carry a selection on both sides. Undo restores text *and*
  selection; a run of typing coalesces into one entry, a paste or a
  replace-all never does.
- **Indentation is the file's, not a setting's.** The unit is read off the
  buffer when it opens — tabs win a tie, and a spaced file reports the step it
  actually uses, which is not always four. Tab inserts that unit, Enter carries
  the line's leading whitespace, a line that opens a block adds one level, and a
  closer waiting on the other side of the caret is pushed onto a line of its own
  at the opening depth. A colon opens a block in Python and nowhere else.
- **A closing bracket comes with its opener, and undoes with it.** One
  transaction, so the pair was one keystroke and reads as one. The closer is
  only added where it would not be in the way — before whitespace, a closer or
  the end of a line, never before a word — and typing a closer over one that is
  already there steps past it rather than doubling it. A quote after a word is
  an apostrophe. `Ctrl-P` turns the whole thing off.
- **Budgets before allocation.** 2 MiB of valid UTF-8 per document, checked
  against `metadata` *and* against a capped reader, because the file can grow
  in between. A transaction that would cross the limit is refused whole. Undo
  history has its own byte and entry budget and reports what it dropped.
- **Dirty is content identity, not a counter.** Undoing back to the saved text
  clears it. A save confirms the snapshot it wrote, so a keystroke that lands
  during the write leaves the buffer dirty — which is the truth.
- **Search limits are two different numbers.** 5 000 results are listed; a
  replace-all scans past that and either rewrites every match or refuses and
  rewrites none.
- **Rows, not frames.** A keystroke damages one line and the renderer repaints
  one row plus the status line — wrapped or not. With wrap on, a frame compares
  each visible line's row count against what is already on screen: a line that
  still takes the same rows repaints only its own, and the first line whose
  height changed reflows the row↔line map, so everything under it repaints and
  nothing over it does.
- **A repaint is a synchronized update.** Every frame, including help, wraps
  its rows, overlays and caret in DEC 2026 begin/end sequences. PTY reads can
  split any write; the daemon's terminal engine holds the body until the end
  sequence arrives, so a scroll cannot publish half of a repaint. This adds two
  escape sequences per frame without a second output buffer in the editor.
  Rows overwrite their full width with padding instead of clearing first.
  `neither_a_scroll_nor_a_keystroke_blanks_the_screen` reads the raw PTY stream
  and rejects screen/line clears during those actions;
  `scroll_resize_and_help_publish_complete_frames` checks the synchronization
  boundary with short writes in standalone and integrated modes. Full clears
  remain for the first frame, width changes and help.
- **One paint per burst under the floor.** The loop waits for input, drains
  every terminal event already queued, then paints once when the queue is empty
  or 8 ms have passed — the same `daemon::terminal::FRAME` floor an attached
  terminal has. Painting *before* the wait left a race where each wheel notch
  saw an empty queue for a moment and published its own full-viewport frame;
  a key repeat or scroll burst is one frame on the wire again.
- **Colour is re-scanned from the edit, not from the top.** A mutation restarts
  the scan on the nearest line above it that the previous scan passed at top
  level, and stops on the first line boundary below it that both scans agree is
  top level; a span is a column pair inside its own line, so the tail is reused
  as it stands. Opening a block comment still recolours what is under it,
  because that is the case where the two scans do not agree again until the
  comment closes.
- **Decorations are viewport-bounded.** Search marks and the bracket pair are
  looked for inside the visible slice (capped at 64 KiB, because one logical
  line can be taller than the screen), recomputed when one of their inputs moves
  and never per frame. The bracket scan is capped at 64 KiB either side, so an
  unmatched brace at the top of a file costs a bounded walk on a caret move
  rather than the whole buffer. A brace inside a string or a comment is text:
  the grammar already said which bytes those are.
- **The decorations do not collide, and none of them picks a colour.** The
  selection owns reverse video, a search hit is underlined, a bracket is
  underlined and bold, an extra caret is one reversed cell, and the caret's line
  number is bold in the default foreground rather than the gutter grey. The
  caret's *row* gets no background wash: the ANSI 16 resolve through the
  theme (see § Language), but none of the sixteen is "the background, slightly
  lifted", and a hard-coded RGB would fight every scheme but the one it was
  picked against. The active-line gutter is the theme-safe half of
  `highlightActiveLine`, and it is the half this surface can have.

## Limits, and what replaces them

- Regular-expression search is opt-in (`Ctrl-E`) and runs on `regex`, whose
  guarantee is linear time in the haystack: there is no catastrophic
  backtracking to time out against, so the budgets sit on the *pattern*, which
  is the input a person can grow without bound — 1 KiB of source and a 1 MiB
  compiled program, both refused before the allocation. A pattern that does not
  compile reports why and matches nothing, because one is invalid on the way to
  being valid while it is still being typed. `.` stops at a line break, an empty
  match is dropped (it would be returned once per byte and never advance a
  find-next), and the compiled program is cached on the query, so
  find-as-you-type pays one compile per edit of the pattern rather than one per
  scan.
- One buffer per process. No splits, no Vim profile.
- Whitespace that is easy to mistake — a tab, a no-break space, a zero-width
  one — draws as a placeholder under `Alt-I`, off by default because it is a
  debugging view rather than a reading one. The glyph takes the character's
  first cell and the rest of a tab's width stays spaces, so nothing after it
  shifts.
- Wrapping is a setting (`Alt-W`), not a property of the mode: integrated
  defaults to on because the pane is a fixed width, but a code file often reads
  better unwrapped even in a narrow column.
- Long lines wrap under the daemon and scroll sideways standalone. Integrated,
  the pane is a fixed width the person cannot widen, so a line too wide for the
  text column continues onto the next row (with a blank gutter) rather than
  running off the edge; the caret, a click and the wheel all follow the wrapped
  rows. Standalone, where the terminal can be widened and code reads better
  unwrapped, the view scrolls horizontally to follow the caret instead. The
  scroll anchor is a *row*, not a line: a logical line taller than the viewport
  is scrolled through within itself, and a wheel notch never overshoots a
  screenful of wrapped text. A caret exactly on a wrap boundary — a line whose
  width is an exact multiple of the text column, caret at its end — has no row
  of its own and is not painted; it is the one position the cell grid cannot
  name.
- **Right-to-left text is stored correctly and laid out wrongly.** The buffer
  holds the file's bytes and every edit is byte-exact, so an Arabic or Hebrew
  file opens, saves and round-trips without damage. What it does *not* do is
  reorder: the view is a cell grid walked left to right, so an RTL run is drawn
  in logical order, and the caret's display column is a count of cells rather
  than a visual position. A mixed-direction line is therefore readable as
  content and misleading as layout. This is a real gap and not a rendering
  detail — the Unicode bidi algorithm is a document-level pass with its own
  state, and half of one (reversing a run without resolving embedding levels)
  produces text that is wrong in a way a person cannot see. Closing it means
  adopting a bidi implementation and giving the view a visual-order row, which
  is a piece of work on the scale of the wrap anchor, not a patch. Until then:
  do not claim CodeMirror parity here, because CodeMirror has the browser doing
  it and this does not.
- The save is optimistic, not exclusive: it compares the revision it loaded
  against the disk before writing and refuses once when they differ, which
  catches an agent that already wrote. It is not a compare-and-swap against a
  program that does not cooperate.
- Movement and deletion are grapheme-based, tabs and wide or combining
  characters occupy the right cells, and control bytes in the file are drawn as
  Unicode control pictures — an `ESC` inside a file is shown, never executed.

## Language

The grammars `editor_core::Grammar` lists, chosen by the file name: its
extension, plus a few basenames that have none (`.env`, `.env.*`, `Makefile`,
`GNUmakefile`, `Dockerfile`, `Dockerfile.*`, `Containerfile`). Never by content:
sniffing it would have to be undone the moment a person types, and a shebang is
a guess.

| Grammar | Extensions | What it knows |
| --- | --- | --- |
| Rust | `rs` | line and block comments, attributes, strings and char literals (a lifetime is not a string), numbers, keywords, `Type` by leading capital, `name(` as a call |
| C-like | `ts` `tsx` `js` `jsx` `mjs` `cjs` `go` `java` `kt` `kts` `c` `h` `cc` `cpp` `hpp` `cs` `swift` `scala` `php` `dart` | the same, without Rust's attributes and lifetimes |
| Prisma | `prisma` | C-like tokens with schema keywords (`model`, `enum`, `datasource`, `generator`, `view`) |
| SQL | `sql` `psql` `pgsql` `mysql` | `--` and `/* */` comments, quotes, numbers, case-insensitive keywords, `name(` as a call |
| HCL | `tf` `tfvars` `hcl` | `#`/`//`/`/* */` comments, quotes, Terraform block keywords, `key =` properties, `name(` as a call |
| Python | `py` `pyi` | `#` comments, triple-quoted strings, numbers, keywords, calls |
| JSON | `json` | keys apart from values, numbers, `true`/`false`/`null` |
| Keyed | `toml` `yaml` `yml` `ini` `cfg` `conf` `env` `tpl`, `.env`, `.env.*` | `[section]`, `key =` / `key:`, dotenv's `export KEY=`, quoted values, `#`/`;` comments, Helm `{{ … }}` actions |
| Shell | `sh` `bash` `zsh` `fish` `mk` `make`, `Makefile`, `GNUmakefile` | `#` comments, quotes, `$VAR` and `${...}`, keywords |
| Markdown | `md` `markdown` `mdx` | headings, quotes, fenced and inline code, links, list bullets |
| HTML | `html` `htm` `xhtml` `xml` `svg` | comments, doctype and processing instructions, tags, attributes, quoted values, entities; `script`/`style`/`textarea`/`title` bodies stay plain so a `<` there is not a tag |
| CSS | `css` | `/* */` comments, at-rules, selectors (tags, `.class`, `#id`, pseudo-classes), properties apart from values, numbers with units, hex colours, `!important`, `name(` as a call, an unquoted `url(...)` as one string; a line inside a rule is coloured by the `{` above it, so an edit there rescans from the rule's start |
| Nix | `nix` | `#` and `/* */` comments, `"…"` and `''…''` strings that may span lines, paths, `name =` bindings |
| Dockerfile | `dockerfile` `containerfile`, `Dockerfile`, `Dockerfile.*`, `Containerfile` | line-leading instructions, `#` comment lines, variables, instruction flags, `KEY=value`; heredoc bodies stay plain |
| HTTP | `http` `rest` | request lines, headers and `{{variables}}` |

Everything else is plain, which is the honest answer rather than a wrong colour.
Against CodeMirror's language packs the gaps are SCSS/Less, Ruby, Lua,
Haskell and the rest of the long tail; each is a scanner arm here, not a
dependency.

Ten scopes. On the `dom` surface a row's spans carry the scope itself
(`EditorScope`), and the pane paints it with the active theme's `editor.scopes`
colours from `themes.json` (`editor/theme.rs`). The TUI paints them as the
ANSI 16 below, and that is not a limitation on the `cells` surface: the GUI
resolves those slots through the active theme's `ansi` palette, so a keyword
lands on the theme's own magenta without a truecolour side-channel. Standalone
it lands on the person's terminal theme, which is the right answer there too.

| Scope | Slot | Scope | Slot |
| --- | --- | --- | --- |
| comment | dark grey | type | cyan |
| keyword | magenta | function | blue |
| control keyword | red | property | dark cyan |
| string | green | constant | dark yellow |
| number | yellow | plain | default |

**Diagnostics are a command somebody configured, run when somebody asks.**
`[editor] diagnostics_command` names one — `["cargo", "check",
"--message-format=short"]`, `["oxlint"]`, anything that prints
`path:line:col: level: message` — and `Alt-C` runs it once in the checkout. Off
by default, and that is the honest default: the daemon would be spawning a build
in somebody's working tree, and what that costs is a question only they can
answer. Not a language server, and deliberately not: a checker that ran by
itself is a subprocess per keystroke.

Findings become gutter marks (`✗`, `!`, `i`) that outrank the git mark on the
one cell, and the caret's own line says what its mark is about. Replacing the
whole set is the clear, so a second run that finds nothing empties the gutter —
the marks mean the *last* answer, not every answer ever given. "No checker
configured" is reported as itself and never as a clean file. The output parse is
a heuristic over ordinary compiler output, so a line that does not parse is not
a diagnostic: a wrong mark is worse than a missing one. Capped at 500 findings
and 4 MiB of output, clamped before the parse. The subprocess runs on the
editor's control thread with `process_group(0)` and the whole group killed on a
timeout — cargo forks rustc, and killing the direct child alone leaves a
grandchild holding the pipes.

**The gutter's marks have details.** `Alt-Enter` on a changed line asks the
daemon what that block replaced and opens a panel with the removed lines and
then the added ones, the way a hunk reads — a modification is what it was before
what it became, not two columns to compare. On demand and not carried with every
mark: the gutter needs only *which* lines changed, and this is the question a
person asks about one of them. Capped at 200 lines a side, truncated and said
so, because a reformatted file is one hunk the length of the file and a panel
that has to be scrolled is not a detail. A block that is gone by the time the
question is asked says so, since the working tree may have moved since the
gutter was drawn.

**Go to definition is a request, not a lookup.** The editor never opens the
checkout, so F12 (or Alt-D, ⌘B in the GUI, Command-click or Ctrl-click on the
identifier) sends the name at the caret to the daemon, together with the caret
— 1-based line, UTF-16 column — and, while the buffer has unsaved changes, its
text. A word alone cannot resolve `this.release`; the caret and the buffer are
what let a resolver answer for this buffer rather than for the file on disk.
The name, `$` included, is validated as an identifier on both sides before it
reaches `git grep` — a name that arrives from a caret must never be able to
become a regex (`SearchKind::Definition`).

The daemon asks a chain of providers (below) on a lookup thread of its own, so
a slow one never holds the editor's control loop; a newer lookup from the same
editor cancels the older one. What comes back is capped at 64 and is
*candidates* unless a provider decided: a single place that a language server,
a binding in scope at the caret, a fresh SCIP index or a complete syntax-index
scan vouches for is followed without asking, and Alt-O comes back from it. A
heuristic single candidate is still a list, because a wrong answer taken
silently is the worst of the three outcomes.
An empty answer names why when a provider knows ("rust-analyzer is indexing").

Following a place in the same buffer moves the caret. Following one in another
file is another request — one buffer per process — and the daemon moves the
caret in the editor that already holds that file, or opens one, then
broadcasts `EditorFocusRequested` so the GUI shows that tab. A place outside the
checkout (a crate in `~/.cargo/registry`, a toolchain's sources) is named by an
opaque id the daemon minted when a resolver returned it; the editor never sends
a path back, and the file opens read-only with no git marks and no disk sync.
Every jump remembers where it started, across files: Alt-O goes back.

The cell surface shows up to five locations and a separate selected signature,
leaving Enter/Escape instructions visible even with a long path. Up/Down or
Tab/Shift-Tab chooses a candidate; Enter follows it and Escape cancels. The DOM
surface publishes the selected candidate through editor status, with the same
keys. Replies must match the pending request; typing, moving, cancelling or
retargeting the file invalidates the lookup so a late reply cannot steal input.
The grep heuristic ranks declarations before local bindings and members
wherever they are; within each, the current file comes first, then its language
family in its directory, then that family anywhere, then the rest, before the
result cap is applied. This improves locality, not type resolution.

TypeScript and JavaScript editors also search installed declaration files
(declaration files) in packages imported by the current file. This covers
NestJS services calling dependency methods such as
`this.queue.upsertJobScheduler`: the candidate is that method's declaration on
BullMQ's `Queue` class, even though `node_modules` is ignored by Git and hidden
in the file tree.
Package lookup uses the nearest installation inside the checkout, including
internal package symlinks; it never follows a package outside that boundary.
This remains a candidate search, without receiver-type resolution or an LSP.

Directly named npm imports restrict dependency reads to the declaring package;
aliases (`import { Queue as Jobs }`) search the exported name. Installed
declarations rank after workspace declarations and before workspace locals and
members; a list already full of declarations stops dependency traversal without
reading more types. Canonically identical dependency paths are scanned only
once per request.

The heuristic is grep, then read. One `git grep -l -w -F` names the files that
mention the word (a directory outside Git is walked instead). Prose and data
files — Markdown, JSON, YAML, TOML, CSS, HTML, text — and `*.min.*` bundles are
dropped; the rest are read closest first, so the budget is spent where the
answer most likely is rather than in path order, and reading stops once enough
declarations sit closer than the next file. Each file is read with its
language's comments and strings from `crates/languages`, carried across lines:
a declaration inside a block comment, a docstring or a template string is never
a candidate, and a Rust lifetime is not a character literal. Brace bodies are
tracked, so an enum variant, a struct field or a class property counts while an
object-literal key or an import list (`import { type Session }`) does not.
Reserved words (`if`, `while`, `return`, …) are not searched at all.

Beyond declaring keywords (`fn`, `class`, `def`, `func`, …) and bindings (`let`,
`const`, `val`, …), candidates include typed functions in Java, C, C++, C# and
Dart (`static int helper(`, `Task<int> Run(`), C `#define` and `typedef` names,
Rust enum variants and struct fields, Go `x :=` and struct fields, Ruby
`def self.name`, Lisp `(defun name`, SQL `CREATE TABLE`, TypeScript class
members and `#private` methods, Python async functions, annotated assignments
and `self`/`cls` attributes, and Kotlin `fun`, generic and extension functions,
extension properties and `typealias`. A keyword-less `name(args) {` counts only
in TypeScript, the C family and shell scripts; in Kotlin and Swift it is as
often a call with a trailing lambda. Nothing resolves imports, inheritance or
overloads semantically. The heuristic reads saved files; the syntax index and a
language server read the unsaved buffer of the file being edited.

A search reads at most 512 files and 32 MiB, each under the ordinary 2 MiB file
cap. Multiline signatures use up to twelve following lines and 4 KiB; a longer
line, such as a minified bundle's, is skipped without marking the search
partial. Dependency scans are bounded to 32 imported packages, 8,192 directory
entries, 16 MiB total and the same file cap. An exhausted budget, a candidate
over the file cap or a cut file list is shown as a partial search, including
when it found no candidates.

### Definition providers

`fs_service::definition::resolve` asks the providers in order, merges what they
say (the same file and line keeps the higher confidence) and stops at the first
*authoritative* answer that is not empty. Within one confidence the provider's
own order stands, which is what keeps a declaration elsewhere above a closer
local binding. ADR-013.

| Provider | Confidence | On by default | What it is |
|---|---|---|---|
| Language server (`[lsp]`) | semantic, authoritative | no | rust-analyzer, typescript-language-server, gopls, pyright, clangd, or any server the config adds. Lazy, one per (server, root), probed before launch, at most `max_servers`, stopped when idle, restarted with backoff and given up after three crashes in five minutes. UTF-16 positions only; `Location` and `LocationLink` both read. While it starts or indexes it answers with a note and the next provider answers. |
| SCIP (`[definitions] scip`) | indexed, authoritative at a caret | no | A prebuilt `index.scip` at the checkout root, read with `metadata()` first and capped at 256 MiB. It answers only for a file no newer than the index, and never for unsaved edits. |
| Syntax index (`[definitions] syntax`) | syntactic, authoritative when it found a declaration and no budget cut | yes | Tree-sitter for Rust, TypeScript/TSX, JavaScript, Python and Go with Forge's own `tags.scm` and `locals.scm`. Grep first, then parse only the files that mention the name, closest first, within 256 files and 16 MiB; definitions are cached per file by length and mtime. A binding in scope at the caret wins outright. |
| Universal Ctags (`[definitions] ctags`) | indexed, never authoritative | no | Installed by the person (GPL, never bundled); the probe refuses macOS's BSD `ctags`. One `ctags --output-format=json` run over the files `git grep -l` named. |
| Grep heuristic | heuristic | always last | The heuristic below, plus installed declaration files. |

**A member access is looked up on its receiver.** With the caret on `b` in
`a.b` (or `this.a.b`, `self.a.b`), the syntax index keeps only the `b`s declared
in what `a` is: `a` itself when it is a module's constant object (its keys, one
level of nesting deep, `as const` and `satisfies` included), or a type the
source file annotates a binding of `a` with — following one destructuring hop,
so `({ data }: Props)` makes `data.amount` the `amount` of `Props.data`'s type.
Every declaration records its nearest container (interface, class, `impl`
type, constant object) and its own annotation for this. When nothing on the
receiver declares `b`, the name's declarations are still listed, demoted to
heuristic so none is followed unasked. Keys of any other object literal are
never declarations.

The syntax index lives in the daemon, not in `forge-editor`; the passage on
tree-sitter below is about the editor's own highlighting. Adding a language to
it is data plus one grammar line: an entry in `crates/languages/languages.toml`,
query files under `crates/syntax-index/queries/`, and a fixture test. Adding a
language server needs no code at all: `[lsp.servers.<id>]` and
`[lsp.languages.<id>] servers = [...]` in the config TOML. A repository can
never name a server, its command or its options, because starting one runs the
checkout's build scripts.

### Local completion and syntax

**Completion is the buffer's own vocabulary.** `Ctrl-Space` offers the words
already in the file that continue the identifier at the caret — no language
server, no index, nothing that leaves the process. Two characters minimum, a
512 KiB window around the caret, twelve candidates, shortest first. The word
being typed is never a candidate for itself, and a prefix with no continuation
says so rather than opening an empty list. Accepting one is a single
transaction, so undo takes the completion and leaves what was typed. A key the
list does not own closes it and still reaches the document, because typing on is
how a person narrows what they meant.

**tree-sitter for highlighting: not now, and here is the test it has to pass.**
(Go to definition does use it, in the daemon; see Definition providers.) It would buy the
long tail of grammars and a real parse tree, and the scanner here is a
hand-rolled approximation that will keep needing arms. Against that: the editor
is a standalone binary that must build with no network and no C toolchain beyond
the one SQLite already needs, each grammar is its own crate or a wasm blob to
ship and version, and the incremental colouring here already re-lexes from the
edit rather than the top — which is most of what an incremental parser was going
to buy. The decision to revisit it is not "is tree-sitter good" but a
measurement: a grammar set that covers what is missing, built for Rust 1.89,
under a licence `deny.toml` accepts, costing less per keystroke on a 2 MiB
buffer than the current scanner's resume-and-resync. Until someone runs that,
adding it would be trading a known cost for an unknown one.

## Accessibility

The pane draws its own rows, so its accessibility node is the surface rather
than a mirror beside it — never a second input path, and never anything read
back off the cells.

- The pane is `role="document"` with its path as the label and read-only
  from the buffer; the window's text is its value. It is not a text field:
  keys go to the pane's `on_key`, and a reader that took it for an input would
  offer editing keys the surface does not implement.
- It says `Line 12 of 300, column 4.` plus the flags a person cannot see — read
  only, unsaved changes, how many carets, how many bytes are selected — and then
  the caret's line as text.
- That line is the one piece of document text on the wire. `EditorState` carries
  `caret_line`, clamped by the editor to 2 KiB and cut on a character boundary,
  because the GUI has no copy of the buffer and the alternative is reading the
  cells back out of the grid the editor just drew. An empty line is announced as
  "blank line": silence is indistinguishable from a failure to announce.
- A polite live region repeats the editor's transient message — `alpha: 3/41`,
  `no match`, a save refusal — which is exactly the status row a person looking
  away from the pane cannot see. A conflict is announced over it, because the
  daemon is what saw the revision mismatch and the editor was only told a reason.
- `editor/aria.rs` holds the rules and is tested on its own; the editor pane is
  wired to them and never reads `viewport.rows`.

What this does **not** claim: VoiceOver does not read every ANSI cell, and the
mirror is not a document a reader can navigate by character or by word. What it
does claim is the checklist worth running by hand — open a file and hear its
path and position, move and hear the line, search and hear `n of m`, save and
hear the result, and be told when the file changed under the buffer.

## Candidates measured

`crossterm` 0.29 was chosen over a widget library: the viewport is arithmetic
either way, and the cell rules want no intermediate buffer to diff. `ratatui`
stays a candidate if layout or widgets earn their cost in a measurement.
crossterm adds a second `signal-hook` (0.3 against alacritty's 0.4) to the
workspace; both are small and permissively licensed.

`regex` was taken over `regex-automata` for find. It was already in the graph
through other crates, so the direct edge adds no node, no license and no
advisory surface, and it brings the replacement side (captures, `$1`) that the
lower-level crate would have meant hand-rolling. Default features are on because
`\w` and `\b` are what a find bar's patterns are made of and both need the
Unicode tables.

A rope is still a candidate for the core's storage. The current `Text` keeps
one `String` plus a line index it shifts rather than rescans, which is enough
for the 2 MiB budget; adopting a rope is a dependency decision that needs a
version compatible with Rust 1.89.

## What the next milestone still has to prove

**A copy leaves through OSC 52.** `Ctrl-C` fills the editor's own register *and*
emits `ESC ] 52 ; c ; <base64> BEL`; `terminal-core` captures the store,
clamping it to `MAX_CLIPBOARD_BYTES` before it is kept, and the daemon
broadcasts `ClipboardStore`. Over that cap nothing leaves: a copy too large for
the terminal is kept in the register alone and the status row says which limit
it hit. The renderer writes the escape inside the frame's DEC 2026 synchronized
update, which is where the PTY test finds it
(`a_drag_and_ctrl_c_leave_an_osc_52_inside_the_synchronized_update`). The Rune
host writes the system clipboard itself — off the thread that carries
keystrokes — and only for a terminal the
window is showing — the focused one or an open editor pane — because OSC 52 lets
whatever runs in a PTY set the clipboard, and a background agent replacing it
would be a real hazard. OSC 52's *read* is never answered, by the engine or by
anyone: it would hand the person's clipboard to the child process.
`a_copy_in_the_editor_reaches_the_host_as_a_clipboard_store` drives the whole
chain: the editor writes the escape into its PTY, the daemon's engine is the
only VT that parses it, and the store arrives keyed on the *editor's* terminal
— which is what lets the host forward this one and refuse one from a background
agent.

What is left. A rendered Markdown document, a CSV table, an SVG and a raster
image open as a preview in the window — a terminal cannot draw them, so that
split is the design rather than a gap. `workbench::preview_kind` decides by
extension, with the same rule the daemon's `ReadImage` uses, because routing a
file to a preview the daemon will refuse bytes for is worse than opening it as
text; text is the default, which is every file the grid can show. An SVG is
read through `ReadImage` and drawn as an image, never as markup: it is a file
from a checkout an agent may have written, and an image cannot run the script
it may carry. What *is* a gap: find-references, which is the
same channel as go-to-definition asking a different question.

The pane draws a scrollbar thumb: `EditorState`
carries `top_line` / `visible_lines` / `total_lines`, so the GUI reports where
the editor's viewport is without keeping a second copy of the text. It is a
read-out and not a handle — the wheel still goes to the TUI, which owns the
viewport, and the pane's renderer opts out of hiding the caret for a scrollback
offset that the editor never moves. `forge-editor` now ships in the bundle
(`scripts/package-macos`, `scripts/package-linux`), so `[editor] executable`
falling back to a `PATH` lookup resolves in a packaged install and not only in
a dev checkout.

End to end, `crates/editor-cli/tests/pty.rs` drives a real PTY in both modes: a
typed character on screen, bracketed paste as one undo step, a resize mid-paste,
CRLF preserved through a save, a control byte drawn rather than executed, a
read-only refusal, a dirty close that asks first, and — integrated — a buffer
that came from the socket, a reveal that moves the caret, a `Ctrl-S` that
becomes a request and never a write, a refusal that is reported, and a display
path that is never opened. `crates/daemon/tests/scenario_editor.rs` covers the
daemon's half: the control socket in the child's environment, the text
`fs-service` read on the child's screen, state surviving a client reconnect,
detach leaving the process alive, a crash marking the session and releasing the
supervisor, a save that reaches the disk through `fs-service`, and a read-only
session that refuses one. Its stand-in reads `CONTROL_VERSION` rather than
hardcoding it, so a bumped wire fails loudly instead of as a mute handshake.

Bracketed paste has an unbounded peak **standalone**, and a bounded one
integrated. crossterm 0.29 accumulates a whole paste into a `String` before it
delivers `Event::Paste`, so the document budget refuses an oversize paste only
once the bytes are already resident. The integrated routes are bounded before
the editor sees them. On `dom` a paste is one `EditorInputEvent::Text`, which
the daemon cuts to `MAX_EDITOR_TEXT_BYTES` on a character boundary
(`editor_wire::clamp_text`) before it forwards it. On `cells` the pane pastes
as any terminal does, and a paste over `MAX_PASTE_BYTES` is refused whole
(`terminal::input::paste_text`) rather than cut: truncating what somebody
pasted into a shell is a worse failure than refusing it.

Standalone, the debt stands, and closing it means owning the input loop rather
than writing a line: crossterm exposes no hook between the read and the
`String`, so a cap needs a VT input parser of our own (CSI and SS3 keys, SGR
mouse, UTF-8, the paste markers). Turning bracketed paste *off* is not the
cheaper version of that — the markers are exactly what stops pasted code being
re-indented as it lands, and stops it arriving as one undo step per character.
