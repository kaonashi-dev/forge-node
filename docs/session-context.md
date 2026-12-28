# Session context and cross-provider mediation

How one Forge session cites another, hands work to a different provider, or
spawns a child — without providers talking to each other.

Source: `crates/daemon/src/context_xfer.rs`, `session_cli.rs`, `core.rs`
(`SendContext` / `CreateChildSession`); `crates/forge-ctl/src/sessions.rs`;
GUI: `apps/blood/src/agents/handoff.blood` (the Continue, Spawn Child and
Send Context forms and the continuation prompt) and `handoff_view.blood`.
Domain: `ChildWorkspacePolicy` and `ContextEnvelope` in [domain.md](./domain.md). Protocol: v18+.

## The rule

**Forge mediates. Providers do not peer.**

Claude cannot call OpenCode, and OpenCode cannot read Claude's transcript. Both talk
only to the daemon (protocol or `forgectl`; `forge-daemon session` and
`forge-daemon context` still run and print a deprecation hint). ACP is Client↔one Agent,
not agent↔agent. Cross-provider work always looks like:

```
session A  →  SendContext / CreateChildSession / handoff  →  daemon  →  session B
```

`B` may use any installed provider. The graph edge (`parent_session_id`) and
an optional `ContextEnvelope` are Forge state.

## Three human gestures

| Gesture | What it does | Graph | Envelope |
|---------|--------------|-------|----------|
| **Continue in a New Session…** | Read this terminal's transcript (`GetSessionTranscript`, at most 4 096 lines / 96 000 bytes) and build an editable continuation prompt that quotes it in a fence, optionally steered by a **Focus** line; on confirmation a *destination* agent (any prompt-taking provider or profile) starts with that prompt as `initial_prompt`. | Child of the source | No (prompt only) |
| **Spawn Child…** | Start a nested agent under this session with an optional typed prompt | Always a child | No (unless you use Send Context → spawn) |
| **Send Context…** | Persist an auditable envelope; either paste it into a live peer or spawn a child that starts with it | Child when spawning | Always |

Handoff leaves the original session running. The capture is read once when the
dialog opens; the prompt is built locally and deterministically
(`continuation_prompt` in `apps/blood/src/agents/handoff.blood`), with no summarizer agent, and tells the
destination that the capture is reference data and the files on disk win.
Editing the Focus line rebuilds the prompt from the capture until the person
edits the prompt itself; from then on their text wins. The launch is an
ordinary `CreateAgentSession` with the source as parent, and the dialog closes
only once that succeeds. Spawn/Send Context are the orchestration primitives;
handoff is “continue this conversation elsewhere” via a reviewed prompt.

## What agents call

Every Forge-launched PTY gets `FORGE_SESSION_ID`, `FORGE_WORKSPACE`,
`FORGE_SOCKET` and the daemon binary's directory prepended on `PATH`. Agents
reach the daemon through the `forge` MCP server first (`list_sessions`,
`read_session`, `spawn_session`, `send_prompt`, …) or the same commands in
`forgectl` (`forgectl guide` is the agent-facing reference):

```bash
# Who is running
forgectl session list

# Cite another session (plain text off its terminal)
forgectl session read <ref> [--lines N] [--max-bytes N]

# Nested agent, any provider; --context is appended to the prompt as a handover
forgectl session spawn --provider opencode --parent self \
  --prompt "Review the plan" --context-file plan.md

# A bounded prompt to an existing agent (SendSessionPrompt; 8 KiB)
forgectl session send <ref> --queue --file report.md
```

These do not write a `ContextEnvelope`. The envelope path (`SendContext`,
`ListContextEnvelopes`) has no `forgectl` command yet; it remains on the
deprecated `forge-daemon context` CLI, which prints a hint and still runs:

```bash
# Hand work to an existing session (PTY paste when live)
forge-daemon context send --to <session-id> \
  --summary "Plan ready" \
  --instructions "Implement tasks 1–3" \
  --include-transcript

# Or spawn the receiver with the same envelope as initial_prompt
forge-daemon context send --spawn-provider claude \
  --summary "Need a second opinion" \
  --include-transcript

# Inbox / outbox for this session (FORGE_SESSION_ID when --session omitted)
forge-daemon context list
```

`--from` defaults to `FORGE_SESSION_ID`. Without either, the CLI refuses.

### Framed delivery

`SendContext` always stores a `ContextEnvelope`. When the target has a live
terminal, the daemon also writes a paste, prefixed `Forge context from
<source>: `, bracketed when the terminal asked for bracketed paste, and with
nothing appended after it, so it is never submitted for the receiver:

```
--- forge context ---
From session <uuid> (<title>)
Summary: …
Instructions:
…
Cited transcript:
```
…
```
--- end forge context ---
```

A spawn path uses the same text as `initial_prompt` (providers that support
launch prompts). `summary` / `instructions` are clamped to 8 KiB each before
store; transcript bytes follow the same budgets as `GetSessionTranscript`.

## Protocol surface

| Request | Answer |
|---------|--------|
| `GetSessionTranscript { session_id, max_lines?, max_bytes? }` | `SessionTranscript` — cite / handoff capture |
| `GetSessionConversation { session_id, max_turns?, max_bytes? }` | `SessionConversation` — an agent's chat turns from its provider's own transcript; `available: false` when Forge cannot read one |
| `CreateChildSession { parent_session_id, kind, provider_id?, profile_id?, role, workspace_policy, initial_prompt? }` | `SessionCreated` |
| `CreateContextEnvelope { envelope }` | `Ack` (persist only) |
| `SendContext { source_session_id, target_session_id? \| spawn?, summary?, instructions?, include_transcript, max_transcript_bytes? }` | `Ack` (deliver) or `SessionCreated` (spawn) |
| `ListContextEnvelopes { session_id }` | `ContextEnvelopes` — source or target |

Exactly one of `target_session_id` or `spawn` on `SendContext`. At least one of
`summary`, `instructions`, or `include_transcript` must be set.

`ChildWorkspacePolicy`: `SameWorkspace`, `NewManagedWorktree`, or
`ExistingWorkspace` (same project; depth ≤ 8, ADR-010).

## Domain objects

- **Session graph** — `parent_session_id` / `root_session_id`; logical, not the
  OS process tree. See [domain.md](./domain.md).
- **ContextEnvelope** — append-only row (`context_envelopes`): source, optional
  target, summary, instructions, artifacts (e.g. `TerminalExcerpt`), optional
  git context, and, for run mail, `run_id` / `task_id` / `kind` / `in_reply_to` /
  `acked_at`. A handoff envelope (`run_id IS NULL`) survives a closed target
  (`SET NULL`) and is deleted with its source; a run envelope survives both
  sessions and goes with its run.

Discovered (external) agent runs are **not** graph nodes: "Continue in a New
Session…" on a History run resumes the provider's own conversation
(`CreateAgentSession { resume }`) as a root session with no
`parent_session_id`.

## What this is not

- Not Claude's rename/send or provider-native “subagent” APIs — those stay
  inside one CLI.
- Not a second surface — `forgectl mcp` serves the same commands as MCP
  tools, and Forge registers it in writable Claude and OpenCode launches.
- Not ACP peer routing — ACP (when wired) remains one client session per
  agent process.

## Related

- [domain.md](./domain.md) — session graph, `ContextEnvelope`, roles
- [protocol.md](./protocol.md) — request table
- [agents.md](./agents.md) — `FORGE_*` env, launch prompts, profiles
- [architecture.md](./architecture.md) — P5 session graph
