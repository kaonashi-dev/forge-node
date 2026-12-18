//! The command contract `forgectl schema` prints. Agents read this, not the manual.

use serde_json::{json, Value};

pub fn schema_value() -> Value {
    json!({
        "program": "forgectl",
        "json": {
            "flag": "--json",
            "env": "FORGECTL_JSON=1",
            "ok": {"ok": true, "result": {}},
            "error": {"ok": false, "error": {"code": "", "message": "", "details": {}, "next": [["forgectl"]]}}
        },
        "exit_codes": [
            {"code": 0, "meaning": "ok or wait condition met"},
            {"code": 1, "meaning": "other daemon refusal"},
            {"code": 2, "meaning": "usage"},
            {"code": 3, "meaning": "unreachable, protocol mismatch, or sandbox_denied"},
            {"code": 4, "meaning": "not found"},
            {"code": 5, "meaning": "conflict, precondition failed, or ambiguous reference"},
            {"code": 6, "meaning": "policy rail"},
            {"code": 124, "meaning": "wait timed out"}
        ],
        "identity_env": ["FORGE_SESSION_ID", "FORGE_RUN_ID", "FORGE_TASK_ID", "FORGE_ATTEMPT_ID"],
        "commands": [
            "status", "guide", "schema", "providers", "config reload",
            "run start", "run list", "run show", "run brief", "run wait", "run close", "run resume",
            "task add", "task list", "task show", "task start", "task review", "task accept",
            "task reject", "task cancel", "task integrate", "task cleanup",
            "context", "report", "report show", "ask", "inbox", "send",
            "state list", "state get", "state set", "state del", "state watch",
            "project list", "workspace list", "workspace remove", "action list", "action run",
            "session list", "session show", "session read", "session changes", "session watch",
            "session spawn",
            "session shell", "session rename", "session send", "session exec", "session wait",
            "session subscribe", "session subscriptions", "session unsubscribe",
            "session signal", "session kill", "session restart", "session close",
            "session external list", "session external read", "session adopt",
            "spec run", "spec draft", "spec brief", "spec save", "spec report", "spec round",
            "spec gate", "spec status", "spec show", "mcp",
            "pr draft",
            "review start", "review show", "review status", "review cancel", "review rules check",
            "review bench",
            "hook"
        ],
        "rules": [
            "state set requires --if-version; 0 is create-only",
            "run wait is level-triggered and returns the triggering items",
            "only an explicit report settles an attempt",
            "ledger mutations deduplicate --request-id; session dispatch does not",
            "session references accept UUID, unique UUID prefix, title or project/title",
            "session send submits only with hook-confirmed idle; queue rejects replacement",
            "session wait uses events; idle is not proof of completed work",
            "session subscribe returns immediately; future idle,waiting,exit notifications arrive in the caller's inbox",
            "session wait --for takes a comma list; idle|waiting|working are agent-only, exit|change fit every session, message watches your own unread inbox",
            "inside a Forge session --project defaults to the caller's checkout and spawn --provider to the caller's agent",
            "a launch prompt plus --context is capped at 64 KiB; session send stays at 8 KiB",
            "spec takes a Claude artifact link, a Markdown path or the text; a missing path exits 4",
            "self and parent are session references relative to FORGE_SESSION_ID",
            "session watch prints one JSON line per change, not one object",
            "session exec types one line only while the shell owns its terminal's foreground",
            "a malformed --timeout is a usage error; waits default to 600s unless a global --timeout is given",
            "a launch refused after creating a worktree names it in details.worktree_created",
            "review start --wait exits 0 only when the run completes; failed, cancelled or interrupted runs exit 1",
            "review start --model and --effort override [review] model and effort; unset uses the provider's own default",
            "mcp serves every agent-facing command as a tool; Forge registers it in writable Claude and OpenCode launches",
            "[orchestration] cross_profile (off|read|full, default read) bounds what a session may read or steer in another profile; a refusal exits 6 with code policy",
            "session adopt exits 5 with details.reason live while a process still owns the run, unless --force",
            "pr draft takes the body from --body, --body-file or stdin"
        ]
    })
}
