// Linux, like the kit. No prompt, project settings or provider credentials.
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { createInterface } from "node:readline";

const binary = resolve(process.argv[2]);
const cwd = process.argv[3], loopback = "http://127.0.0.1:1";
const env = { PATH: process.env.PATH, HOME: cwd, TMPDIR: cwd, OPENAI_COMPAT_BASE_URL: loopback,
  OPENAI_BASE_URL: loopback, ANTHROPIC_BASE_URL: loopback, OPENROUTER_BASE_URL: loopback };
const options = { cwd, env, timeout: 10000, killSignal: "SIGKILL" };
const startup_ms = [], rss_kib = [];
for (let i = -3; i < 20; i++) {
  const start = performance.now();
  const result = spawnSync(binary, ["--version"], { ...options, stdio: "ignore" });
  const elapsed = performance.now() - start;
  if (result.status !== 0) throw result.error ?? new Error("ader --version failed");
  if (i >= 0) startup_ms.push(elapsed);
}
for (let i = 0; i < 3; i++) {
  const child = spawn(binary, ["--mode", "rpc", "--model", "openai-compat/mock"], {
    ...options, stdio: ["pipe", "pipe", "inherit"],
  });
  const closed = once(child, "close");
  const lines = createInterface({ input: child.stdout });
  // Wait for a real ready signal. Keep stdin open through the RSS measurement.
  const ready = once(lines, "line");
  child.stdin.on("error", err => console.error("Could not request RPC state:", err.message));
  child.stdin.write('{"type":"get_state"}\n');
  try {
    const [line] = await Promise.race([ready, closed.then(() => [])]);
    if (!line) throw new Error("ader RPC exited before reporting idle");
    const state = JSON.parse(line);
    if (!state.success || state.command !== "get_state" || state.data.isStreaming !== false || state.data.tasksRun !== 0) {
      throw new Error("ader RPC did not report idle");
    }
    const status = readFileSync("/proc/" + child.pid + "/status", "utf8");
    const rss = /^VmRSS:\s+(\d+) kB$/m.exec(status);
    if (!rss || Number(rss[1]) <= 0) throw new Error("no usable VmRSS in procfs");
    rss_kib.push(Number(rss[1]));
  } finally {
    child.stdin.end();
    const [code] = await closed;
    if (code !== 0) throw new Error("idle ader exited unsuccessfully");
  }
}
console.log(JSON.stringify({ startup_ms, rss_kib }));
