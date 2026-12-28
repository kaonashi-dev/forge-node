import { mkdtempSync, mkdirSync, writeFileSync, existsSync, rmSync, realpathSync } from "fs";
import { join, resolve } from "path";
import { spawn, spawnSync } from "child_process";
import { once } from "events";

const tools = resolve(import.meta.dir, "../../../../target/forge-tools");
const ctl = join(tools, "bin/forgectl");
const WIRE_GOLD = join(tools, "bin/wire-gold");
const socket = "./s.sock";
const uuid = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/g;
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
  let resolveDone: () => void;
  const done = new Promise<void>((r) => (resolveDone = r));
  let buffered = Buffer.alloc(0);
  const sock = await Bun.connect({
    unix: socket,
    socket: {
      data(_s, chunk) {
        buffered = Buffer.concat([buffered, Buffer.from(chunk)]);
        while (buffered.length >= 4 && buffered.length >= 4 + buffered.readUInt32BE(0)) {
          const len = buffered.readUInt32BE(0);
          if (buffered.subarray(4, 4 + len).includes("Response")) resolveDone();
          buffered = buffered.subarray(4 + len);
        }
      },
    },
  });
  sock.write(encode("ClientMessage", { Hello: { protocol_version: 53, client_version: "compare", client_kind: "Cli", caller_session_id: null } }));
  sock.write(encode("ClientMessage", { Request: { request_id: 1, body } }));
  await Promise.race([done, Bun.sleep(5000).then(() => { throw Error("no project reply"); })]);
  sock.end();
}

async function exercise(binary: string) {
  const cwd = process.cwd();
  const root = realpathSync(mkdtempSync(join(tools, "tmp/ledger-")));
  const home = join(root, "home");
  const repo = join(root, "repo");
  mkdirSync(home);
  mkdirSync(repo);
  process.chdir(root);
  writeFileSync(join(root, "claude"), '#!/bin/sh\nif [ "$1" = --version ]; then echo "Claude Code 1.0.0"; exit; fi\nexec /bin/cat\n', { mode: 0o755 });
  const env = { PATH: root + ":/usr/bin:/bin", SHELL: "/bin/sh", HOME: root, TMPDIR: root + "/", FORGE_SOCKET: socket, FORGE_HOME: home };
  const git = (...args: string[]) => {
    const date = "2020-01-01T00:00:00Z";
    const out = spawnSync("git", args, { cwd: repo, env: { ...env, GIT_AUTHOR_DATE: date, GIT_COMMITTER_DATE: date } });
    if (out.status) throw Error(out.stderr.toString());
  };
  git("init", "-q", "-b", "main");
  git("config", "user.name", "Test");
  git("config", "user.email", "t@t");
  git("commit", "--allow-empty", "-qm", "init");
  const boot = () => spawn(binary, [], { env, stdio: ["ignore", "ignore", "inherit"] });
  let daemon = boot();
  let exit = once(daemon, "exit");
  try {
    for (let i = 0; i < 100 && !existsSync(socket); i++) await Bun.sleep(50);
    await raw({ AddProject: { path: repo } });
    const results: string[] = [];
    const ids = new Map<string, string>();
    const normalize = (s: string) => s.replaceAll(root, "ROOT").replace(uuid, id => {
      if (!ids.has(id)) ids.set(id, "ID" + ids.size);
      return ids.get(id)!;
    }).replace(/\d{4}-\d\d-\d\dT[0-9:.+-]+Z?/g, "TIME");
    const call = (args: string[], identity: Record<string, string> = {}) => {
      const out = spawnSync(ctl, ["--json", ...args], { env: { ...env, ...identity }, encoding: "utf8", timeout: 12000 });
      const line = normalize(args.join(" ") + " => " + out.status + " " + out.stdout.trim() + out.stderr.trim());
      if (process.argv.includes("--verbose")) console.log(line);
      results.push(line);
      return JSON.parse(out.stdout || "{}").result;
    };
    call(["status"]);
    const start = ["--request-id", "create", "run", "start", "--objective", "Ship", "--controller", "none", "--integration", "current", "--project", "repo"];
    call(start);
    call(start);
    const run: string = call(["run", "list"])[0].run.id;
    const runEnv = { FORGE_RUN_ID: run };
    call(["run", "brief", run, "--set", "scope", "--if-version", "0"]);
    call(["run", "brief", run, "--set", "stale", "--if-version", "0"]);
    for (const args of [["get", "missing"], ["set", "key", "42", "--if-version", "0"], ["set", "key", "0", "--if-version", "0"], ["list"], ["get", "key"], ["del", "key", "--if-version", "1"]]) call(["state", ...args], runEnv);
    call(["send", "--to", "controller", "note"], runEnv);
    call(["inbox", "--run", run]);
    call(["task", "add", "--title", "First", "--spec", "build"], runEnv);
    const task: string = call(["run", "show", run]).tasks[0].id;
    call(["task", "review", task], runEnv);
    call(["task", "accept", task], runEnv);
    call(["task", "add", "--title", "Next", "--after", task], runEnv);
    call(["task", "list", "--ready"], runEnv);
    call(["task", "start", task, "--provider", "claude", "--placement", "integration"], runEnv);
    const a = call(["run", "show", run]).attempts[0];
    const worker = { ...runEnv, FORGE_TASK_ID: task, FORGE_ATTEMPT_ID: a.id, FORGE_SESSION_ID: a.session_id };
    call(["context"], worker);
    call(["ask", "why"], worker);
    call(["run", "wait", run, "--for", "attention", "--timeout", "1"]);
    call(["send", "--to", "task:" + task, "--kind", "answer", "because"], runEnv);
    call(["inbox", "--wait", "--timeout", "1"], worker);
    call(["inbox", "--ack-all"], worker);
    call(["task", "review", task, "--patch"], runEnv);
    const report = ["report", "--done", "--summary", "done"];
    call(report, { ...worker, FORGE_SESSION_ID: run });
    call(report, worker);
    call(report, worker);
    call(["task", "accept", task], runEnv);
    call(["task", "list", "--ready"], runEnv);
    call(["task", "cleanup", task], runEnv);
    call(["run", "resume", run, "--provider", "claude"]);
    call(["run", "close", run, "--cancel"]);
    const led = call(["run", "start", "--project", "repo", "--objective", "Led", "--controller", "agent:claude"]);
    const controller = { FORGE_RUN_ID: led.run_id, FORGE_SESSION_ID: led.controller_session_id };
    const assigned = call(["task", "add", "--title", "Implement"], controller);
    const child = call(["task", "start", assigned.task_id, "--provider", "claude"], controller);
    const coder = { FORGE_RUN_ID: led.run_id, FORGE_SESSION_ID: child.session_id, FORGE_TASK_ID: assigned.task_id, FORGE_ATTEMPT_ID: child.attempt_id };
    call(["session", "subscribe", child.session_id, "--for", "idle,exit"], controller);
    call(["session", "subscriptions"], controller);
    call(["session", "subscribe", led.controller_session_id], coder);
    call(["session", "unsubscribe", child.session_id], controller);
    call(["ask", "continue?"], coder);
    call(["state", "set", "progress", "42", "--if-version", "0"], coder);
    daemon.kill();
    await exit;
    daemon = boot();
    exit = once(daemon, "exit");
    for (let i = 0; i < 100 && !existsSync(socket); i++) await Bun.sleep(50);
    const restored = call(["run", "show", led.run_id]);
    if (!restored?.attempts[0]?.lost_reason) throw Error("live attempt survived restart");
    call(["state", "list"], { FORGE_RUN_ID: led.run_id });
    call(["run", "resume", led.run_id, "--provider", "claude"]);
    return results;
  } finally {
    daemon.kill();
    await exit;
    process.chdir(cwd);
    rmSync(root, { recursive: true, force: true });
  }
}

const rust = await exercise(join(tools, "bin/forge-daemon"));
const blood = await exercise(join(tools, "tmp/forge-daemon"));
const diffs = rust.filter((s, i) => {
  if (s === blood[i]) return false;
  console.log("Rust:", s, "\nBlood:", blood[i]);
  return true;
});
console.log(rust.length - diffs.length, "identical,", diffs.length, "different");
if (diffs.length) process.exitCode = 1;
