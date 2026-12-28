// Runs the same forgectl commands through two binaries against one isolated reference daemon and
// diffs stdout, stderr and exit status. Usage:
//   FORGE_BIN_DIR=<dir> bun compare.ts
// Only what must differ between two runs is normalized: ids, timestamps, the scratch directory and
// each binary's own path.
import { mkdtempSync, mkdirSync, writeFileSync, existsSync, rmSync, realpathSync } from "fs";
import { join, resolve } from "path";
import { tmpdir } from "os";
import { spawn, spawnSync } from "child_process";

const binary = (name: string, file: string): string => {
  const i = process.argv.indexOf(`--${name}`);
  if (i >= 0 && process.argv[i + 1]) return resolve(process.argv[i + 1]);
  if (!process.env.FORGE_BIN_DIR) throw new Error(`set FORGE_BIN_DIR or pass --${name}`);
  return resolve(process.env.FORGE_BIN_DIR, file);
};
const REF = binary("ref", "forgectl");
const NEW = binary("new", "forgectl-blood");
const DAEMON = binary("daemon", "forge-daemon");
const WIRE_GOLD = binary("wire-gold", "wire-gold");
const verbose = process.argv.includes("--verbose");

const root = realpathSync(mkdtempSync(join(tmpdir(), "fctl-")));
process.chdir(root);
const home = join(root, "home");
const socket = "./s.sock";
const repo = join(root, "repo");
mkdirSync(home);
mkdirSync(repo);
const git = (args: string[], cwd = repo) => spawnSync("git", args, { cwd, encoding: "utf8" });
git(["init", "-q", "-b", "main"]);
writeFileSync(join(repo, "README.md"), "hello\n");
git(["add", "."]);
git(["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init"]);
writeFileSync(join(root, "plan.md"), "Do the thing.\n");
writeFileSync(join(root, "big.md"), "x".repeat(70000));
writeFileSync(join(root, "bad.txt"), Buffer.from([0x61, 0xff, 0x62]));
writeFileSync(join(root, "corpus.toml"), "this is not toml = = =\n");

const baseEnv: Record<string, string> = {
  PATH: process.env.PATH ?? "/usr/bin:/bin",
  HOME: root,
  TMPDIR: root + "/",
  FORGE_SOCKET: socket,
  FORGE_HOME: home,
};

const daemon = spawn(DAEMON, [], { env: baseEnv, stdio: ["ignore", "ignore", "ignore"] });
const waitFor = async (check: () => boolean, ms: number) => {
  const end = Date.now() + ms;
  while (!check() && Date.now() < end) await Bun.sleep(50);
};
await waitFor(() => existsSync(socket), 10000);

// ---- Raw protocol, for what forgectl itself cannot do (adding a project).
const encode = (type: string, value: unknown): Buffer => {
  const out = spawnSync(WIRE_GOLD, [type], { input: JSON.stringify(value), encoding: "utf8" });
  if (out.status !== 0) throw new Error(`wire-gold: ${out.stderr}`);
  const payload = Buffer.from(out.stdout.trim(), "hex");
  const frame = Buffer.alloc(4 + payload.length);
  frame.writeUInt32BE(payload.length, 0);
  payload.copy(frame, 4);
  return frame;
};
async function raw(body: unknown): Promise<void> {
  const replies: Buffer[] = [];
  let resolveDone: () => void;
  const done = new Promise<void>((r) => (resolveDone = r));
  let buffered = Buffer.alloc(0);
  let frames = 0;
  const sock = await Bun.connect({
    unix: socket,
    socket: {
      data(_s, chunk) {
        buffered = Buffer.concat([buffered, Buffer.from(chunk)]);
        while (buffered.length >= 4 && buffered.length >= 4 + buffered.readUInt32BE(0)) {
          const len = buffered.readUInt32BE(0);
          replies.push(buffered.subarray(4, 4 + len));
          buffered = buffered.subarray(4 + len);
          frames++;
          if (frames >= 2) resolveDone();
        }
      },
    },
  });
  sock.write(encode("ClientMessage", { Hello: { protocol_version: 53, client_version: "compare", client_kind: "Cli", caller_session_id: null } }));
  sock.write(encode("ClientMessage", { Request: { request_id: 1, body } }));
  await Promise.race([done, Bun.sleep(5000)]);
  sock.end();
}
await raw({ AddProject: { path: repo } });
await Bun.sleep(300);

// ---- Running both binaries.
/// `between` runs through the reference binary after its turn, to undo what it changed.
type Case = { args: string[]; env?: Record<string, string>; stdin?: string; between?: string[] };
type Out = { stdout: string; stderr: string; status: number | null };
const run = (bin: string, c: Case): Out => {
  const out = spawnSync(bin, c.args, { env: { ...baseEnv, ...(c.env ?? {}) }, input: c.stdin ?? "", encoding: "utf8", timeout: 60000, cwd: root });
  return { stdout: out.stdout ?? "", stderr: out.stderr ?? "", status: out.status };
};
const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
const normalize = (text: string, bin: string): string => {
  const ids = new Map<string, string>();
  return text
    .split(bin).join("<forgectl>")
    .replace(UUID, (id) => {
      if (!ids.has(id)) ids.set(id, `<id${ids.size + 1}>`);
      return ids.get(id)!;
    })
    .replace(/"prefix": ?"[0-9a-f]{8}"/g, '"prefix":"<prefix>"')
    .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z/g, "<ts>")
    .split(root).join("<root>");
};

const results: { label: string; same: boolean; detail?: string }[] = [];
const compare = (c: Case, valid?: (out: Out) => boolean) => {
  const label = c.args.join(" ") + (c.env ? ` [${Object.keys(c.env).join(",")}]` : "");
  const a = run(REF, c);
  if (c.between) run(REF, { args: c.between });
  const b = run(NEW, c);
  const na = { stdout: normalize(a.stdout, REF), stderr: normalize(a.stderr, REF), status: a.status };
  const nb = { stdout: normalize(b.stdout, NEW), stderr: normalize(b.stderr, NEW), status: b.status };
  const same = na.stdout === nb.stdout && na.stderr === nb.stderr && na.status === nb.status && (!valid || valid(b));
  let detail: string | undefined;
  if (!same) {
    detail = `  ref exit ${na.status}, new exit ${nb.status}\n`;
    if (na.stdout !== nb.stdout) detail += `  stdout ref: ${JSON.stringify(na.stdout.slice(0, 600))}\n  stdout new: ${JSON.stringify(nb.stdout.slice(0, 600))}\n`;
    if (na.stderr !== nb.stderr) detail += `  stderr ref: ${JSON.stringify(na.stderr.slice(0, 600))}\n  stderr new: ${JSON.stringify(nb.stderr.slice(0, 600))}\n`;
  }
  results.push({ label, same, detail });
};

const json = ["--json"];
const cases: Case[] = [];
const add = (args: string[], extra: Partial<Case> = {}) => cases.push({ args, ...extra });

// Daemon-free commands.
for (const topic of ["", "controller", "worker", "messages", "board", "integration", "errors", "sessions", "spec", "nope"]) {
  add(topic ? ["guide", topic] : ["guide"]);
  add([...json, "guide", ...(topic ? [topic] : [])]);
}
add(["schema"]);
add([...json, "schema"]);
add(["hook", "--state", "idle"]);
add(["hook", "--state", "working"], { env: { FORGE_SESSION_ID: "00000000-0000-7000-8000-000000000000" } });
add(["--timeout", "abc", "status"]);
add([...json, "--timeout", "abc", "status"]);
add(["status"], { env: { FORGE_SOCKET: "./nope.sock" } });
add([...json, "status"], { env: { FORGE_SOCKET: "./nope.sock" } });
add(["providers"], { env: { FORGE_SOCKET: "./nope.sock" } });

// Reads against a daemon with one project and no runs.
for (const args of [
  ["status"], ["providers"], ["project", "list"], ["workspace", "list"], ["workspace", "list", "--project", "repo"],
  ["workspace", "list", "--project", "nope"], ["action", "list", "--project", "repo"], ["action", "run", "x", "--project", "repo"],
  ["run", "list"], ["run", "show"], ["run", "show", "abc"], ["run", "show", "0000000000"], ["task", "list"], ["task", "show", "abcdefgh"],
  ["context"], ["inbox"], ["state", "list"], ["session", "list"], ["session", "list", "--kind", "shell"], ["session", "list", "--active"],
  ["session", "list", "--profile", "default"], ["session", "list", "--profile", "nope"], ["session", "show", "nope"],
  ["session", "show", "self"], ["session", "read", "nope"], ["session", "external", "list"], ["session", "external", "read", "abcdefgh"],
  ["session", "subscriptions"], ["spec", "status"], ["spec", "show", "abcdefgh"], ["review", "status"], ["review", "status", "--workspace", "zzzzzzzz"],
  ["review", "show", "not-an-id"], ["report", "--done", "--summary", "x"], ["report"], ["pr", "draft", "--title", "t", "--branch", "b", "--commit", "c", "--body", "x"],
  ["ask", "q"], ["send", "--to", "controller", "hi"], ["run", "wait", "--for", "nope"], ["session", "wait", "x", "--for", "idle", "--timeout", "1"],
  ["run", "start", "--objective", "x", "--project", "nope"], ["run", "start"], ["session", "spawn"], ["session", "shell"],
  ["session", "shell", "--project", "repo", "--name", "  "], ["session", "spawn", "--project", "repo"],
  ["session", "spawn", "--project", "repo", "--provider", "nope"], ["review", "graph", "query", "--callers", "f"],
]) {
  add(args);
  add([...json, ...args]);
}
add(["session", "show", "self"], { env: { FORGE_SESSION_ID: "00000000-0000-7000-8000-000000000000" } });
add(["config", "reload"], { env: { FORGE_SESSION_ID: "00000000-0000-7000-8000-000000000000" } });

// A run, a task and the board.
add([...json, "run", "start", "--objective", "Ship it", "--controller", "none", "--integration", "current", "--project", "repo"]);
add([...json, "run", "list"]);
add(["run", "list", "--active"]);
add(["run", "list", "--project", "repo"]);
add([...json, "state", "set", "decision/db", '{"use":"sqlite"}', "--if-version", "0"], { between: ["state", "del", "decision/db", "--if-version", "1"] });
add([...json, "state", "list"]);

for (const c of cases) compare(c);

// After both binaries created a run, run-relative reads see two.
for (const args of [["run", "show"], ["state", "get", "decision/db"], ["context"]]) {
  compare({ args });
  compare({ args: [...json, ...args] });
}

// ---- Scenarios on that run and on a shell, from crates/forge-ctl/tests. Setup goes through the
// reference binary alone; what is compared runs through both.
const refJson = (args: string[], env: Record<string, string> = {}) => JSON.parse(run(REF, { args: ["--json", ...args], env }).stdout || "{}");
const runId: string = refJson(["run", "list"]).result?.[0]?.run?.id ?? "none";
const runEnv = { FORGE_RUN_ID: runId };
refJson(["task", "add", "--run", runId, "--title", "First", "--spec", "do it", "--acceptance", "tests pass"]);
const taskId: string = refJson(["run", "show", runId]).result?.tasks?.[0]?.id ?? "none";
for (const c of [
  { args: ["run", "show", runId] },
  { args: ["task", "list", "--run", runId] },
  { args: ["task", "list", "--run", runId, "--ready"] },
  { args: ["task", "show", taskId.slice(0, 8)] },
  { args: ["task", "review", taskId] },
  { args: ["task", "add", "--run", runId, "--title", "Second", "--after", taskId] },
  { args: ["task", "add", "--run", runId, "--title", "Third", "--after", "zzzzzzzz"] },
  { args: ["report", "show", taskId] },
  { args: ["run", "brief", runId, "--set", "stale", "--if-version", "99"] },
  { args: ["send", "--to", "controller", "status update"], env: runEnv },
  { args: ["send", "--to", "nobody", "hello"], env: runEnv },
  { args: ["inbox", "--run", runId] },
  { args: ["state", "list"], env: runEnv },
  { args: ["state", "get", "missing"], env: runEnv },
  { args: ["state", "watch", "missing", "--timeout", "1"], env: runEnv },
  { args: ["state", "set", "Bad Key", "1", "--if-version", "0"], env: runEnv },
  { args: ["run", "wait", runId, "--for", "settled", "--timeout", "1"] },
  { args: ["run", "wait", runId, "--for", "attention", "--timeout", "1"] },
  { args: ["context"], env: { ...runEnv, FORGE_TASK_ID: taskId } },
  { args: ["task", "accept", taskId] },
  { args: ["task", "integrate", taskId, "--abort"] },
  { args: ["task", "start", taskId, "--provider", "nope", "--placement", "bogus"] },
] as Case[]) {
  compare(c);
  compare({ ...c, args: ["--json", ...c.args] });
}
refJson(["session", "shell", "--project", "repo", "--name", "sh"]);
await Bun.sleep(1500);
const concurrent = [
  { jsonrpc: "2.0", id: "slow", method: "tools/call", params: { name: "wait_session", arguments: { session: "sh", for: "exit", timeout: 12 }, _meta: { progressToken: "wait" } } },
  { jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: "slow" } },
  { jsonrpc: "2.0", id: "fast", method: "tools/call", params: { name: "list_projects" } },
];
compare({ args: ["mcp"], stdin: concurrent.map((line) => JSON.stringify(line)).join("\n") + "\n" }, (out) => {
  const lines = out.stdout.trim().split("\n");
  if (out.status !== 0 || lines.length !== 3) return false;
  const [fast, progress, slow] = lines.map((line) => JSON.parse(line));
  return fast.id === "fast" && fast.result?.isError === false &&
    progress.method === "notifications/progress" && progress.params?.progressToken === "wait" && progress.params?.progress === 10 &&
    slow.id === "slow" && slow.result?.structuredContent?.error?.code === "timeout";
});
for (const c of [
  { args: ["session", "list"] },
  { args: ["session", "list", "--kind", "shell", "--active"] },
  { args: ["session", "show", "sh"] },
  { args: ["session", "show", "repo/sh"] },
  { args: ["session", "changes", "sh"] },
  { args: ["session", "wait", "sh", "--for", "idle", "--timeout", "1"] },
  { args: ["session", "wait", "sh", "--for", "exit", "--timeout", "1"] },
  { args: ["session", "watch", "sh", "--timeout", "1"] },
  { args: ["session", "send", "sh", "--text", "hello"] },
  { args: ["session", "rename", "sh", "sh"] },
  { args: ["session", "rename", "sh", "  "] },
  { args: ["session", "close", "sh"] },
  { args: ["session", "spawn", "--project", "repo", "--provider", "claude", "--read-only", "--model", "x", "--effort", "nope"] },
  { args: ["workspace", "remove", "zzzzzzzz"] },
] as Case[]) {
  compare(c);
  compare({ ...c, args: ["--json", ...c.args] });
}

// ---- MCP over stdio.
const mcpLines = [
  JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2024-11-05" } }),
  JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }),
  JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list" }),
  JSON.stringify({ jsonrpc: "2.0", id: 3, method: "ping" }),
  JSON.stringify({ jsonrpc: "2.0", id: "s", method: "tools/call", params: { name: "status", arguments: {} } }),
  JSON.stringify({ jsonrpc: "2.0", id: 5, method: "tools/call", params: { name: "list_projects" } }),
  JSON.stringify({ jsonrpc: "2.0", id: 6, method: "tools/call", params: { name: "guide", arguments: { topic: "worker" } } }),
  JSON.stringify({ jsonrpc: "2.0", id: 7, method: "tools/call", params: { name: "nope", arguments: {} } }),
  JSON.stringify({ jsonrpc: "2.0", id: 8, method: "tools/call", params: { name: "read_session", arguments: { session: "s", lines: 0 } } }),
  JSON.stringify({ jsonrpc: "2.0", id: 9, method: "tools/call", params: { name: "show_session", arguments: { session: "nope" } } }),
  JSON.stringify({ jsonrpc: "2.0", id: 10, method: "tools/call", params: { name: "spec_brief", arguments: { spec: "-" } } }),
  JSON.stringify({ jsonrpc: "2.0", id: 11, method: "nope" }),
  JSON.stringify({ jsonrpc: "1.0", id: 12, method: "ping" }),
  "{not json",
  JSON.stringify({ jsonrpc: "2.0", id: 1.5e2, method: "ping" }),
  JSON.stringify({ jsonrpc: "2.0", id: [1], method: "ping" }),
  JSON.stringify({ jsonrpc: "2.0", id: 13, method: "tools/call", params: { name: "state_set", arguments: { key: "k", value: "1", if_version: 0, request_id: "" } } }),
  JSON.stringify({ jsonrpc: "2.0", id: 14, method: "tools/call", params: { name: "run_list", arguments: { active: true } } }),
];
for (const [label, env] of [["mcp session", {}], ["mcp worker", { FORGE_ATTEMPT_ID: "00000000-0000-7000-8000-000000000000" }], ["mcp controller", { FORGE_RUN_ID: "00000000-0000-7000-8000-000000000000" }]] as const) {
  const lines = label === "mcp session" ? mcpLines : [mcpLines[2]];
  const env2 = { ...baseEnv, ...env };
  const a = spawnSync(REF, ["mcp"], { env: env2, input: lines.join("\n") + "\n", encoding: "utf8", timeout: 60000, cwd: root });
  const b = spawnSync(NEW, ["mcp"], { env: env2, input: lines.join("\n") + "\n", encoding: "utf8", timeout: 60000, cwd: root });
  const sortLines = (t: string) => t.split("\n").filter(Boolean).sort().join("\n");
  const na = normalize(sortLines(a.stdout ?? ""), REF);
  const nb = normalize(sortLines(b.stdout ?? ""), NEW);
  const same = na === nb && a.status === b.status;
  results.push({ label, same, detail: same ? undefined : `  ref: ${JSON.stringify(na.slice(0, 1500))}\n  new: ${JSON.stringify(nb.slice(0, 1500))}\n  exit ${a.status}/${b.status}` });
}

daemon.kill("SIGTERM");
await Bun.sleep(300);
process.chdir(tmpdir());
rmSync(root, { recursive: true, force: true });

const failed = results.filter((r) => !r.same);
for (const r of results) if (verbose || !r.same) console.log(`${r.same ? "same" : "DIFF"}  ${r.label}${r.detail ? "\n" + r.detail : ""}`);
console.log(`\n${results.length - failed.length} identical, ${failed.length} differing`);
process.exit(failed.length ? 1 : 0);
