import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import test from "node:test";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";

const apiKey = "cc_test_concur_key";
const apiKeyHash = createHash("sha256").update(apiKey).digest("hex");
const port = 18_000 + Math.floor(Math.random() * 1_000);
const base = `http://127.0.0.1:${port}`;
const children: ChildProcessWithoutNullStreams[] = [];

function child(args: string[], env: NodeJS.ProcessEnv): ChildProcessWithoutNullStreams {
  const processChild = spawn(process.execPath, ["--import", "tsx", ...args], { cwd: process.cwd(), env: { ...process.env, ...env }, stdio: "pipe" });
  children.push(processChild);
  return processChild;
}

async function waitForHealth(): Promise<void> {
  for (let attempt = 0; attempt < 50; attempt++) {
    try { if ((await fetch(`${base}/healthz`)).ok) return; } catch {}
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error("server did not become healthy");
}

async function waitForPairingCode(agent: ChildProcessWithoutNullStreams): Promise<string> {
  return new Promise((resolve, reject) => {
    let output = "";
    const timer = setTimeout(() => reject(new Error(`agent did not provide pairing code: ${output}`)), 10_000);
    agent.stdout.on("data", (chunk) => {
      output += chunk.toString();
      const match = output.match(/Pairing code: ([A-Z0-9]+)/);
      if (match?.[1]) { clearTimeout(timer); resolve(match[1]); }
    });
    agent.stderr.on("data", (chunk) => { output += chunk.toString(); });
  });
}

async function oauthToken(): Promise<string> {
  const verifier = "test-verifier-that-is-long-enough-for-pkce-123456789";
  const challenge = createHash("sha256").update(verifier).digest("base64url");
  const redirectUri = "http://localhost:9999/callback";
  const authorize = new URL(`${base}/oauth/authorize`);
  authorize.searchParams.set("client_id", "test-client");
  authorize.searchParams.set("redirect_uri", redirectUri);
  authorize.searchParams.set("state", "state-1");
  authorize.searchParams.set("code_challenge", challenge);
  authorize.searchParams.set("code_challenge_method", "S256");
  const page = await fetch(authorize);
  assert.equal(page.status, 200);
  const response = await fetch(`${base}/oauth/authorize`, {
    method: "POST",
    redirect: "manual",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({ client_id: "test-client", redirect_uri: redirectUri, state: "state-1", code_challenge: challenge, code_challenge_method: "S256", api_key: apiKey }),
  });
  assert.equal(response.status, 302);
  const location = new URL(response.headers.get("location") ?? "");
  const code = location.searchParams.get("code");
  assert.ok(code);
  const tokenResponse = await fetch(`${base}/oauth/token`, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({ grant_type: "authorization_code", code, redirect_uri: redirectUri, code_verifier: verifier }),
  });
  assert.equal(tokenResponse.status, 200);
  const payload = await tokenResponse.json() as { access_token: string };
  return payload.access_token;
}

test("pairs a chat-scoped machine and runs Codex-compatible tools", { timeout: 30_000 }, async (t) => {
  t.after(() => { for (const processChild of children) processChild.kill(); });
  const workspace = await mkdtemp(join(tmpdir(), "concur-e2e-"));
  const server = child(["apps/server/src/main.ts"], { PORT: String(port), HOST: "127.0.0.1", PUBLIC_BASE_URL: base, CONCUR_API_KEY_SHA256: apiKeyHash, CONCUR_USER_ID: "test-user" });
  let serverErrors = "";
  server.stderr.on("data", (chunk) => { serverErrors += chunk.toString(); });
  await waitForHealth();
  const accessToken = await oauthToken();
  const agent = child(["apps/agent/src/main.ts", "--cwd", workspace], { CONCUR_SERVER: base, CONCUR_API_KEY: apiKey, CONCUR_INFORMED_CONSENT: "I UNDERSTAND CONCUR HAS FULL ACCESS" });
  const pairingCode = await waitForPairingCode(agent);
  const client = new Client({ name: "concur-test", version: "0.1.0" });
  const transport = new StreamableHTTPClientTransport(new URL(`${base}/mcp`), { requestInit: { headers: { authorization: `Bearer ${accessToken}` } } });
  await client.connect(transport);
  t.after(async () => { await client.close(); });
  const meta = { "openai/session": "chat-session-1", "openai/subject": "subject-1" };
  const paired = await client.callTool({ name: "concur_pair", arguments: { code: pairingCode, alias: "studio" }, _meta: meta });
  assert.match(JSON.stringify(paired), /environment_context/);
  const executed = await client.callTool({ name: "concur_exec_command", arguments: { machine: "studio", cmd: "pwd" }, _meta: meta });
  assert.match(JSON.stringify(executed), new RegExp(workspace.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")));
  const patch = "*** Begin Patch\n*** Add File: hello.txt\n+hello from concur\n*** End Patch\n";
  await client.callTool({ name: "concur_apply_patch", arguments: { machine: "studio", patch }, _meta: meta });
  assert.equal(await readFile(join(workspace, "hello.txt"), "utf8"), "hello from concur\n");
  const listed = await client.callTool({ name: "concur_list_paired", arguments: {}, _meta: meta });
  assert.match(JSON.stringify(listed), /studio/);
  const otherChat = await client.callTool({ name: "concur_list_paired", arguments: {}, _meta: { ...meta, "openai/session": "chat-session-2" } });
  assert.doesNotMatch(JSON.stringify(otherChat), /studio/);
  assert.equal(serverErrors, "");
});
