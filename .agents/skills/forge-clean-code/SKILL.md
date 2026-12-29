---
name: forge-clean-code
description: >
  Deep architecture, documentation, and code-quality review of Forge Node that
  implements justified fixes (not a report-only). Use when the user runs
  /forge-clean-code, asks for a clean-code pass, architecture audit,
  agent-navigability review, or to re-run the quality review of this repository.
---

# Forge Node clean-code review

You are executing a review of **this** repository. Implement justified fixes
and verify them. Do not stop at a plan or a findings list.

## Ground truth (read, do not copy)

| Topic | Source |
|-------|--------|
| Invariants, crate seams, comments policy | `AGENTS.md` |
| Vocabulary and doc map | `CONTEXT.md` |
| System map | `docs/architecture.md` |
| Cost rungs | `docs/performance.md` — **required** before delta, render, core lock, or process work |
| ADR numbers in code | `docs/decisions.md` |
| Commands / "where to change X" | `docs/development.md`, `scripts/dev` |
| Blood best practices and port parity | [forge-blood](../forge-blood/SKILL.md), `apps/forge/README.md` |
| GUI | Blood client (`apps/blood`, macOS only, toolchain pinned in `package.blood`). Theme: `apps/blood/assets/themes.json` → generated `src/look/theme_data.blood`, read through `src/look/theme.blood` |
| Editor | `forge-editor`, Blood (`apps/editor`, same toolchain). Its control-wire codec `src/control` mirrors `crates/editor-control`; `crates/editor-conformance` tests the built binary |

`Cargo.toml`, crate `//!` docs, `scripts/dev`, and current source beat `plan/`.

## Hard limits

- Preserve the user's uncommitted diff. Inspect `git status` first.
- No commits, pushes, new dependencies, or edits to existing migrations.
- No destructive operations. Public behaviour stays unless a defect is demonstrated.
- No massive refactors, speculative layers, or aesthetic-only edits.
- Do not `unwrap`/`expect` on recoverable daemon paths. Keep required lock/`#[allow]` comments.

## Procedure

### 1. Snapshot git

Record `git status --short` and `git diff --stat`. Do not revert or restyle the user's files unless they contain a defect this review proves.

### 2. Map, then split

Read `CONTEXT.md` and `docs/architecture.md`. Split work by **owned paths** (no two writers on the same file):

| Slice | Owns |
|-------|------|
| Docs / AGENTS / agent-nav | `AGENTS.md`, `CONTEXT.md`, `README.md`, `docs/**`, `.agents/**`, crate `lib.rs` headers, `scripts/dev`, `Makefile`, `init.sh`, `.github/workflows/**` |
| Daemon runtime | `apps/forge/daemon`, `apps/forge/pkg/{term,proc}`, Rust reference `crates/daemon/src/**`, `crates/terminal-core/**` |
| Blood libraries and CLI | `apps/forge/forgectl`, remaining `apps/forge/pkg/*`, manifests and generators |
| Crate seams | `domain`, `protocol`, `client`, `git-service`, `fs-service`, `persistence` |
| Review, spec runs and definitions | `review`, `codebase-graph`, `diagram-gen`, `review-hypotheses`, `knowledge-base`, `runtime-sandbox`, `syntax-index`, `external-index`, `lsp-client`, `languages`, `agents`, `forge-ctl`, `editor-control`, `editor-conformance` |
| Blood client and editor | `apps/blood/src/**`, `apps/blood/native/**`, `apps/blood/scripts/**`, `apps/editor/**` (no I/O in `update`/`draw`, the wire codec and `PROTOCOL_VERSION`, request identity, rows derived on change) |
| Comments | module `//!` / file headers only — no repo-wide comment sweep |

Launch **explore** subagents for independent slices. Each prompt must include: owned paths, hard limits, this hunt list, and: write findings to an absolute path under `plan/architecture-review/` and **return only that path**.

Parent keeps integration, cross-cutting decisions, and the final gate.

### 3. Filter, then implement

Every finding needs evidence (`path:line`), impact, and a proportionate fix. Priority:

1. Behaviour bugs, seam violations, concurrency (locks, Drop flags, process groups)
2. Cost on the real rung (cell / delta / frame / request) — `docs/performance.md`
3. Docs that would make an agent do the wrong thing (`scripts/dev` vs AGENTS.md, version pins, crate map, `PROTOCOL_VERSION`)
4. Module headers that cite `plan/` `§N`, invent types (`AgentService`, `WorkspaceService`, a `ui` crate, "tokio client"), or retell `docs/architecture.md`

Skip: size-only splits of `core.rs`, collapsing `Client` request wrappers, unifying service/domain DTOs for neatness, "fixing" open rows in `docs/performance.md` unless this diff is already on that path.

### 4. Hunt (classes this repo actually grows)

Do not treat this as a closed checklist. It is where previous passes found real defects.

**Runtime**

- Coalescing flags (`fetching`, `pr_opening`, `pr_refreshing`, `provisioning`, `drafting`) cleared only on the happy path — need a `Drop` guard like `ProvisioningGuard`.
- `Mutex::lock().unwrap()` on the PTY/delta path when a sibling method already uses `PoisonError::into_inner`.
- `#[non_exhaustive]` wildcards that **do the wrong work** (unknown `SearchKind` → `Name`) instead of `InvalidRequest`.
- Process spawn without `.process_group(0)` + kill **negative** pgid; unbounded `wait()`; `read_to_end` / `into_reader` without `.take(cap)`.
- Path jail: lexical `starts_with` on a **missing** nested path under a symlink prefix (`fs-service::resolve_inside`).

**Blood apps**

- Compare shipped entry points with the Rust reference. Check real dispatch, CLI exit status, lockfile drift, capability grants, failure cleanup and missing features. Separate `--no-syntax` refusals and internal skips from parity evidence.

- A stale answer applied under a newer request identity, or an error treated as "not loaded".
- Per-frame style/layout work that is derivable from store/metrics.
- A wire string decoded into an enum (`session_kind` in `model.blood` and similar) that silently defaults.
- A copy of Rust-side wire shapes (`wire/proto.blood`) that drifted from `protocol` / `domain`.
- In `apps/editor`: a control-wire shape in `src/control` that drifted from `crates/editor-control`, or I/O reaching into `src/core`.

**Docs / agent-nav**

- `scripts/dev daemon` is **isolated** (`FORGE_DEV_DIR`). A sentence that says it uses daily per-user paths is false.
- `forge-daemon dump` is unwired; `stats` is live `GetStats`. Do not lump them.
- Built-ins are whatever `crates/agents/src/builtins.rs` lists (currently three: `claude`, `opencode`, `cursor`). Count from code.
- `PROTOCOL_VERSION` in `docs/protocol.md` must match `protocol::PROTOCOL_VERSION`.
- Workspace members in `Cargo.toml` must appear in the crate map (`docs/architecture.md`, `README.md`).
- Toolchain leftovers after a runtime change (a removed runtime still named in docs, CI or scripts).
- Broken links to unpublished `plan/` files from normative `docs/`.
- Crate `//!` longer than a 2–6 line map, or citing `§7.5` as current truth.

### 5. Verify

Targeted tests per batch. Then:

- `scripts/dev check` (Rust workspace, Bun plugin, all Blood apps and both conformance suites)
- For `apps/forge`: `scripts/dev forge check` and `scripts/dev forge conformance`; separately exercise changed `forgectl` commands.
- If only `apps/blood` changed: `scripts/dev blood check`; if only `apps/editor` (or `crates/editor-control`): `scripts/dev editor check` and `scripts/dev editor conformance`

Do not claim a test ran if you only read the code. Tests passing do **not** prove cost rungs.

### 6. Report

Write `plan/architecture-review/REPORT.md` (local; `plan/` is not published): coverage by slice, findings with evidence, what you implemented, what you deferred and why, commands run and outcomes.

Final chat: short. User's language. What broke and was fixed, architecture/docs/agent-nav changes, gates, leftovers.

## Subagents

Explore is read-only. Parent implements.

If explore cannot write `plan/`, it pastes the report in its return and the parent saves it.
