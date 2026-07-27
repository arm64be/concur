#!/usr/bin/env node
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { hostname, platform, arch } from "node:os";
import { resolve } from "node:path";
import { createInterface } from "node:readline/promises";
import process from "node:process";
import WebSocket from "ws";
import type {
  AgentExecuteRequest,
  AgentExecuteResponse,
  EnvironmentSnapshot,
  RegistrationResponse,
} from "@concur/protocol";

const CONSENT = "I UNDERSTAND CONCUR HAS FULL ACCESS";
const sessions = new Map<number, ChildProcessWithoutNullStreams>();
let nextSessionId = 1;

function argument(name: string): string | undefined {
  const index = process.argv.indexOf(name);
  return index >= 0 ? process.argv[index + 1] : undefined;
}

async function confirmFullAccess(): Promise<void> {
  if (process.env.CONCUR_INFORMED_CONSENT === CONSENT || process.argv.includes("--yes-i-understand-full-access")) return;
  if (!process.stdin.isTTY) throw new Error(`Full-access consent is required. Set CONCUR_INFORMED_CONSENT to '${CONSENT}'.`);
  process.stderr.write("\nConcur grants paired ChatGPT conversations unrestricted shell and filesystem access as your user. Commands may read secrets, alter or delete files, install software, and transmit data.\n\n");
  const prompt = createInterface({ input: process.stdin, output: process.stderr });
  const response = await prompt.question(`Type exactly '${CONSENT}' to continue: `);
  prompt.close();
  if (response !== CONSENT) throw new Error("Full-access consent was not granted.");
}

function shellForPlatform(): string {
  return process.env.SHELL ?? (process.platform === "win32" ? "powershell" : "/bin/sh");
}

function environment(deviceId: string, cwd: string): EnvironmentSnapshot {
  const timezone = Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
  return {
    deviceId,
    cwd,
    shell: shellForPlatform().split(/[\\/]/).at(-1) ?? shellForPlatform(),
    hostname: hostname(),
    os: platform(),
    arch: arch(),
    currentDate: new Date().toISOString().slice(0, 10),
    timezone,
  };
}

function collect(child: ChildProcessWithoutNullStreams, yieldTimeMs: number, maxBytes: number): Promise<{ output: string; exitCode?: number; running: boolean }> {
  return new Promise((resolveResult) => {
    let output = "";
    let finished = false;
    const append = (chunk: Buffer) => { output = (output + chunk.toString("utf8")).slice(-maxBytes); };
    child.stdout.on("data", append);
    child.stderr.on("data", append);
    child.once("close", (code) => {
      if (finished) return;
      finished = true;
      resolveResult({ output, exitCode: code ?? 1, running: false });
    });
    setTimeout(() => {
      if (finished) return;
      finished = true;
      resolveResult({ output, running: true });
    }, yieldTimeMs).unref();
  });
}

async function execCommand(args: Record<string, unknown>, defaultCwd: string) {
  const cmd = String(args.cmd ?? "");
  if (!cmd) throw new Error("cmd is required");
  const cwd = resolve(String(args.workdir ?? defaultCwd));
  const shell = String(args.shell ?? shellForPlatform());
  const login = args.login !== false;
  const shellArgs = process.platform === "win32" ? ["-Command", cmd] : [login ? "-lc" : "-c", cmd];
  const child = spawn(shell, shellArgs, { cwd, env: process.env, stdio: "pipe" });
  const sessionId = nextSessionId++;
  sessions.set(sessionId, child);
  child.once("close", () => sessions.delete(sessionId));
  const yieldTimeMs = Math.max(250, Math.min(30_000, Number(args.yield_time_ms ?? 10_000)));
  const maxBytes = Math.max(1_024, Math.min(2_000_000, Number(args.max_output_tokens ?? 10_000) * 4));
  const result = await collect(child, yieldTimeMs, maxBytes);
  return result.running ? { ...result, sessionId } : result;
}

async function writeStdin(args: Record<string, unknown>) {
  const sessionId = Number(args.session_id);
  const child = sessions.get(sessionId);
  if (!child) throw new Error(`unknown or completed session ${sessionId}`);
  const chars = String(args.chars ?? "");
  if (chars) child.stdin.write(chars);
  const yieldTimeMs = Math.max(250, Math.min(300_000, Number(args.yield_time_ms ?? (chars ? 250 : 5_000))));
  const maxBytes = Math.max(1_024, Math.min(2_000_000, Number(args.max_output_tokens ?? 10_000) * 4));
  const result = await collect(child, yieldTimeMs, maxBytes);
  return result.running ? { ...result, sessionId } : result;
}

async function applyPatch(args: Record<string, unknown>, defaultCwd: string) {
  const patch = String(args.patch ?? "");
  if (!patch) throw new Error("patch is required");
  const cwd = resolve(String(args.workdir ?? defaultCwd));
  const codex = process.env.CONCUR_CODEX_BIN ?? "codex";
  const child = spawn(codex, ["--codex-run-as-apply-patch", patch], { cwd, env: process.env, stdio: "pipe" });
  const result = await collect(child, 30_000, 2_000_000);
  if (result.running) {
    child.kill();
    throw new Error("apply_patch exceeded 30 seconds");
  }
  if (result.exitCode !== 0) throw new Error(result.output || `apply_patch exited ${result.exitCode}`);
  return result;
}

async function execute(request: AgentExecuteRequest, defaultCwd: string): Promise<unknown> {
  switch (request.tool) {
    case "concur_exec_command": return execCommand(request.args, defaultCwd);
    case "concur_write_stdin": return writeStdin(request.args);
    case "concur_apply_patch": return applyPatch(request.args, defaultCwd);
  }
}

async function main() {
  await confirmFullAccess();
  const server = (argument("--server") ?? process.env.CONCUR_SERVER ?? "http://127.0.0.1:8791").replace(/\/$/, "");
  const apiKey = argument("--api-key") ?? process.env.CONCUR_API_KEY;
  if (!apiKey) throw new Error("Provide CONCUR_API_KEY or --api-key.");
  const cwd = resolve(argument("--cwd") ?? process.cwd());
  const deviceId = createHash("sha256").update(`${hostname()}\0${platform()}\0${arch()}`).digest("hex").slice(0, 24);
  const response = await fetch(`${server}/agent/register`, {
    method: "POST",
    headers: { authorization: `Bearer ${apiKey}`, "content-type": "application/json" },
    body: JSON.stringify({ deviceId, environment: environment(deviceId, cwd) }),
  });
  if (!response.ok) throw new Error(`registration failed: ${response.status} ${await response.text()}`);
  const registration = await response.json() as RegistrationResponse;
  process.stdout.write(`Pairing code: ${registration.pairingCode}\nExpires: ${registration.pairingExpiresAt}\nDefault directory: ${cwd}\n`);
  const websocketUrl = new URL(registration.websocketUrl, server);
  websocketUrl.searchParams.set("token", registration.agentToken);
  const socket = new WebSocket(websocketUrl);
  socket.on("open", () => socket.send(JSON.stringify({ type: "hello", environment: environment(deviceId, cwd) })));
  socket.on("message", async (raw) => {
    let request: AgentExecuteRequest;
    try { request = JSON.parse(raw.toString()) as AgentExecuteRequest; } catch { return; }
    if (request.type !== "execute") return;
    let responseMessage: AgentExecuteResponse;
    try {
      responseMessage = { type: "result", requestId: request.requestId, ok: true, result: await execute(request, cwd) };
    } catch (error) {
      responseMessage = { type: "result", requestId: request.requestId, ok: false, error: error instanceof Error ? error.message : String(error) };
    }
    socket.send(JSON.stringify(responseMessage));
  });
  socket.on("close", () => { process.stderr.write("Concur relay disconnected.\n"); process.exitCode = 1; });
}

main().catch((error) => { process.stderr.write(`${error instanceof Error ? error.message : error}\n`); process.exit(1); });
