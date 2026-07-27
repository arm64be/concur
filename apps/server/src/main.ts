import { createHash, randomBytes, randomUUID, timingSafeEqual } from "node:crypto";
import { createServer } from "node:http";
import process from "node:process";
import express, { type Request, type Response } from "express";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { createMcpExpressApp } from "@modelcontextprotocol/sdk/server/express.js";
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js";
import type { AuthInfo } from "@modelcontextprotocol/sdk/server/auth/types.js";
import { z } from "zod";
import { WebSocketServer, type WebSocket } from "ws";
import {
  environmentContext,
  type AgentExecuteResponse,
  type AgentTool,
  type EnvironmentSnapshot,
} from "@concur/protocol";

type Device = {
  deviceId: string;
  userId: string;
  environment: EnvironmentSnapshot;
  socket?: WebSocket;
};

type Pairing = { deviceId: string; userId: string; expiresAt: number };
type Binding = { alias: string; deviceId: string; userId: string; session: string };
type AccessToken = { userId: string; clientId: string; expiresAt: number; scopes: string[] };
type AuthCode = { userId: string; clientId: string; redirectUri: string; challenge?: string; expiresAt: number };

const port = Number(process.env.PORT ?? 8791);
const host = process.env.HOST ?? "127.0.0.1";
const publicBaseUrl = (process.env.PUBLIC_BASE_URL ?? `http://${host}:${port}`).replace(/\/$/, "");
const publicHostname = new URL(publicBaseUrl).hostname;
const resource = `${publicBaseUrl}/mcp`;
const issuer = publicBaseUrl;
const configuredApiKeyHash = process.env.CONCUR_API_KEY_SHA256 ?? "";
const configuredUserId = process.env.CONCUR_USER_ID ?? "dev-user";

const devices = new Map<string, Device>();
const agentTokens = new Map<string, { deviceId: string; userId: string; expiresAt: number }>();
const pairings = new Map<string, Pairing>();
const bindings = new Map<string, Binding>();
const accessTokens = new Map<string, AccessToken>();
const refreshTokens = new Map<string, AccessToken>();
const authCodes = new Map<string, AuthCode>();
const oauthClients = new Map<string, { redirectUris: string[] }>();
const pending = new Map<string, { resolve: (value: unknown) => void; reject: (error: Error) => void; timer: NodeJS.Timeout }>();

const token = (bytes = 32) => randomBytes(bytes).toString("base64url");
const sha256 = (value: string) => createHash("sha256").update(value).digest("hex");

function constantTimeEqualHex(left: string, right: string): boolean {
  if (!left || left.length !== right.length) return false;
  return timingSafeEqual(Buffer.from(left, "hex"), Buffer.from(right, "hex"));
}

function authenticateApiKey(header: string | undefined): string | undefined {
  const value = header?.match(/^Bearer\s+(.+)$/i)?.[1];
  if (!value || !constantTimeEqualHex(sha256(value), configuredApiKeyHash)) return undefined;
  return configuredUserId;
}

function authenticateAccessToken(header: string | undefined): { token: string; auth: AccessToken } | undefined {
  const value = header?.match(/^Bearer\s+(.+)$/i)?.[1];
  const auth = value ? accessTokens.get(value) : undefined;
  if (!value || !auth || auth.expiresAt <= Date.now()) return undefined;
  return { token: value, auth };
}

function sessionFrom(extra: { _meta?: unknown }): string {
  const meta = (extra._meta ?? {}) as Record<string, unknown>;
  const session = meta["openai/session"];
  if (typeof session !== "string" || !session) throw new Error("ChatGPT did not provide openai/session metadata; Concur pairings must be conversation-scoped.");
  return session;
}

function bindingKey(userId: string, session: string, alias: string): string {
  return `${userId}\0${session}\0${alias.toLowerCase()}`;
}

function userFrom(extra: { authInfo?: AuthInfo }): string {
  const userId = extra.authInfo?.extra?.userId;
  if (typeof userId !== "string") throw new Error("Concur authentication is required.");
  return userId;
}

function resolveBinding(extra: { authInfo?: AuthInfo; _meta?: unknown }, alias: string): Binding {
  const userId = userFrom(extra);
  const session = sessionFrom(extra);
  const binding = bindings.get(bindingKey(userId, session, alias));
  if (!binding) throw new Error(`No machine '${alias}' is paired in this ChatGPT conversation.`);
  return binding;
}

async function dispatch(binding: Binding, tool: AgentTool, args: Record<string, unknown>): Promise<unknown> {
  const device = devices.get(binding.deviceId);
  if (!device?.socket || device.socket.readyState !== device.socket.OPEN) throw new Error(`Machine '${binding.alias}' is offline.`);
  const requestId = randomUUID();
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pending.delete(requestId);
      reject(new Error(`${tool} timed out after 60 seconds`));
    }, 60_000);
    pending.set(requestId, { resolve, reject, timer });
    device.socket?.send(JSON.stringify({ type: "execute", requestId, tool, args }));
  });
}

function toolResult(value: unknown) {
  return { content: [{ type: "text" as const, text: JSON.stringify(value, null, 2) }], structuredContent: value as Record<string, unknown> };
}

function createConcurMcpServer(): McpServer {
  const server = new McpServer({ name: "concur", version: "0.1.0" }, {
    instructions: "Concur attaches user-owned full-access machines to this ChatGPT conversation. Pair with concur_pair, use the returned alias as machine on execution calls, and treat its environment_context as the machine's execution environment. workdir is optional and defaults to the agent startup directory.",
  });

  server.registerTool("concur_pair", {
    title: "Pair a Concur machine",
    description: "Pair a short-lived device code to this ChatGPT conversation under an alias and return its Codex-style environment context.",
    inputSchema: { code: z.string().min(4), alias: z.string().regex(/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,31}$/) },
    annotations: { readOnlyHint: false, destructiveHint: false, idempotentHint: false },
  }, async ({ code, alias }, extra) => {
    const userId = userFrom(extra);
    const session = sessionFrom(extra);
    const normalizedCode = code.toUpperCase().replace(/[^A-Z0-9]/g, "");
    const pairing = pairings.get(normalizedCode);
    if (!pairing || pairing.expiresAt <= Date.now()) throw new Error("Pairing code is invalid or expired.");
    if (pairing.userId !== userId) throw new Error("This machine belongs to a different Concur user.");
    const device = devices.get(pairing.deviceId);
    if (!device) throw new Error("The paired machine is unavailable.");
    const binding = { alias, deviceId: device.deviceId, userId, session };
    bindings.set(bindingKey(userId, session, alias), binding);
    pairings.delete(normalizedCode);
    const context = environmentContext(alias, device.environment);
    const structured = { alias, status: device.socket ? "available" : "offline", ...device.environment, environmentContext: context };
    return { content: [{ type: "text", text: context }], structuredContent: structured };
  });

  server.registerTool("concur_unpair", {
    title: "Unpair a Concur machine",
    description: "Remove one machine alias from this ChatGPT conversation only.",
    inputSchema: { alias: z.string() },
    annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: true },
  }, async ({ alias }, extra) => {
    const userId = userFrom(extra);
    const session = sessionFrom(extra);
    const removed = bindings.delete(bindingKey(userId, session, alias));
    return toolResult({ alias, removed });
  });

  server.registerTool("concur_list_paired", {
    title: "List paired Concur machines",
    description: "List machine aliases paired to this ChatGPT conversation.",
    inputSchema: {},
    annotations: { readOnlyHint: true, destructiveHint: false, idempotentHint: true },
  }, async (_args, extra) => {
    const userId = userFrom(extra);
    const session = sessionFrom(extra);
    const machines = [...bindings.values()].filter((binding) => binding.userId === userId && binding.session === session).map((binding) => {
      const device = devices.get(binding.deviceId);
      return { alias: binding.alias, status: device?.socket ? "available" : "offline", environment: device?.environment };
    });
    return toolResult({ machines });
  });

  server.registerTool("concur_exec_command", {
    title: "Run a command on a Concur machine",
    description: "Run a shell command with informed-consent full access, returning output or a session ID.",
    inputSchema: {
      machine: z.string(), cmd: z.string(), workdir: z.string().optional(), shell: z.string().optional(), login: z.boolean().optional(), tty: z.boolean().optional(), yield_time_ms: z.number().optional(), max_output_tokens: z.number().optional(),
    },
    annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: false },
  }, async ({ machine, ...args }, extra) => toolResult(await dispatch(resolveBinding(extra, machine), "concur_exec_command", args)));

  server.registerTool("concur_write_stdin", {
    title: "Write to a Concur command session",
    description: "Write characters to or poll an ongoing command session on a paired machine.",
    inputSchema: { machine: z.string(), session_id: z.number(), chars: z.string().optional(), yield_time_ms: z.number().optional(), max_output_tokens: z.number().optional() },
    annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: false },
  }, async ({ machine, ...args }, extra) => toolResult(await dispatch(resolveBinding(extra, machine), "concur_write_stdin", args)));

  server.registerTool("concur_apply_patch", {
    title: "Apply a Codex patch on a Concur machine",
    description: "Apply a Codex apply_patch payload with informed-consent full filesystem access. workdir defaults to the agent startup directory.",
    inputSchema: { machine: z.string(), patch: z.string(), workdir: z.string().optional() },
    annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: false },
  }, async ({ machine, ...args }, extra) => toolResult(await dispatch(resolveBinding(extra, machine), "concur_apply_patch", args)));
  return server;
}

function htmlEscape(value: string): string {
  return value.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;");
}

function validRedirect(uri: string): boolean {
  const allowed = (process.env.CONCUR_ALLOWED_REDIRECT_PREFIXES ?? "https://chatgpt.com/connector/oauth/,http://127.0.0.1:,http://localhost:").split(",");
  return allowed.some((prefix) => uri.startsWith(prefix));
}

const app = createMcpExpressApp({
  host,
  allowedHosts: [...new Set([publicHostname, host, "127.0.0.1", "localhost", "::1"])],
});
app.use(express.urlencoded({ extended: false }));

app.get("/", (_req, res) => res.type("html").send(`<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Concur</title><style>body{font:16px system-ui;max-width:760px;margin:10vh auto;padding:24px;line-height:1.5}code{background:#eee;padding:.15em .35em;border-radius:4px}</style></head><body><h1>Concur</h1><p>Connect a ChatGPT web conversation to a user-owned machine with informed-consent full shell and filesystem access.</p><p>MCP endpoint: <code>${htmlEscape(resource)}</code></p><p><a href="https://github.com/arm64be/concur">Source code</a></p></body></html>`));
app.get("/healthz", (_req, res) => res.json({ ok: true, service: "concur", version: "0.1.0" }));

app.get("/.well-known/oauth-protected-resource", (_req, res) => res.json({ resource, authorization_servers: [issuer], scopes_supported: ["concur.full_access"], resource_documentation: `${publicBaseUrl}/` }));
app.get("/.well-known/oauth-authorization-server", (_req, res) => res.json({
  issuer,
  authorization_endpoint: `${publicBaseUrl}/oauth/authorize`,
  token_endpoint: `${publicBaseUrl}/oauth/token`,
  registration_endpoint: `${publicBaseUrl}/oauth/register`,
  response_types_supported: ["code"],
  grant_types_supported: ["authorization_code", "refresh_token"],
  code_challenge_methods_supported: ["S256"],
  token_endpoint_auth_methods_supported: ["none"],
  scopes_supported: ["concur.full_access"],
}));

app.post("/oauth/register", (req, res) => {
  const redirectUris = Array.isArray(req.body?.redirect_uris) ? req.body.redirect_uris.filter((uri: unknown): uri is string => typeof uri === "string" && validRedirect(uri)) : [];
  if (!redirectUris.length) return res.status(400).json({ error: "invalid_redirect_uri" });
  const clientId = `concur_client_${token(18)}`;
  oauthClients.set(clientId, { redirectUris });
  return res.status(201).json({ client_id: clientId, client_id_issued_at: Math.floor(Date.now() / 1000), redirect_uris: redirectUris, token_endpoint_auth_method: "none" });
});

app.get("/oauth/authorize", (req, res) => {
  const query = req.query as Record<string, string>;
  const redirectUri = query.redirect_uri ?? "";
  if (!validRedirect(redirectUri)) return res.status(400).send("Invalid redirect URI");
  const fields = ["client_id", "redirect_uri", "state", "code_challenge", "code_challenge_method", "scope", "resource"].map((name) => `<input type="hidden" name="${name}" value="${htmlEscape(query[name] ?? "")}">`).join("");
  return res.type("html").send(`<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Connect Concur</title><style>body{font:16px system-ui;max-width:560px;margin:10vh auto;padding:24px}input,button{font:inherit;padding:12px;width:100%;box-sizing:border-box;margin:.5rem 0}.warning{background:#fff1d6;padding:16px;border-radius:8px}</style></head><body><h1>Connect Concur</h1><div class="warning"><strong>Full-access connection</strong><p>Concur lets this ChatGPT conversation run arbitrary commands and modify any file accessible to your operating-system user on paired machines.</p></div><form method="post" action="${htmlEscape(`${publicBaseUrl}/oauth/authorize`)}">${fields}<label>Concur API key<input name="api_key" type="password" required autocomplete="off"></label><button type="submit">I understand — connect Concur</button></form></body></html>`);
});

app.post("/oauth/authorize", (req, res) => {
  const redirectUri = String(req.body.redirect_uri ?? "");
  const clientId = String(req.body.client_id ?? "");
  if (!validRedirect(redirectUri) || !constantTimeEqualHex(sha256(String(req.body.api_key ?? "")), configuredApiKeyHash)) return res.status(401).send("Invalid Concur API key or redirect URI");
  const code = token(24);
  const challenge = String(req.body.code_challenge ?? "") || undefined;
  authCodes.set(code, { userId: configuredUserId, clientId, redirectUri, ...(challenge ? { challenge } : {}), expiresAt: Date.now() + 5 * 60_000 });
  const target = new URL(redirectUri);
  target.searchParams.set("code", code);
  if (req.body.state) target.searchParams.set("state", String(req.body.state));
  return res.redirect(target.toString());
});

app.post("/oauth/token", (req, res) => {
  const grantType = String(req.body.grant_type ?? "");
  let auth: AccessToken | undefined;
  if (grantType === "authorization_code") {
    const code = String(req.body.code ?? "");
    const stored = authCodes.get(code);
    if (!stored || stored.expiresAt <= Date.now() || stored.redirectUri !== String(req.body.redirect_uri ?? "")) return res.status(400).json({ error: "invalid_grant" });
    if (stored.challenge) {
      const actual = createHash("sha256").update(String(req.body.code_verifier ?? "")).digest("base64url");
      if (actual !== stored.challenge) return res.status(400).json({ error: "invalid_grant", error_description: "PKCE verification failed" });
    }
    authCodes.delete(code);
    auth = { userId: stored.userId, clientId: stored.clientId, expiresAt: Date.now() + 60 * 60_000, scopes: ["concur.full_access"] };
  } else if (grantType === "refresh_token") {
    const previous = refreshTokens.get(String(req.body.refresh_token ?? ""));
    if (!previous) return res.status(400).json({ error: "invalid_grant" });
    auth = { ...previous, expiresAt: Date.now() + 60 * 60_000 };
  } else return res.status(400).json({ error: "unsupported_grant_type" });
  const accessToken = token();
  const refreshToken = token();
  accessTokens.set(accessToken, auth);
  refreshTokens.set(refreshToken, auth);
  return res.json({ access_token: accessToken, token_type: "Bearer", expires_in: 3600, refresh_token: refreshToken, scope: auth.scopes.join(" ") });
});

app.post("/agent/register", (req, res) => {
  const userId = authenticateApiKey(req.header("authorization"));
  if (!userId) return res.status(401).json({ error: "invalid_api_key" });
  const environment = req.body?.environment as EnvironmentSnapshot | undefined;
  const deviceId = String(req.body?.deviceId ?? environment?.deviceId ?? "");
  if (!deviceId || !environment) return res.status(400).json({ error: "invalid_device" });
  devices.set(deviceId, { deviceId, userId, environment });
  const agentToken = token();
  agentTokens.set(agentToken, { deviceId, userId, expiresAt: Date.now() + 24 * 60 * 60_000 });
  const pairingCode = token(7).toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 8);
  const expiresAt = Date.now() + 10 * 60_000;
  pairings.set(pairingCode, { deviceId, userId, expiresAt });
  const websocketUrl = `${publicBaseUrl.replace(/^http/, "ws")}/agent/ws`;
  return res.json({ deviceId, agentToken, pairingCode, pairingExpiresAt: new Date(expiresAt).toISOString(), websocketUrl });
});

app.all("/mcp", async (req: Request & { auth?: AuthInfo }, res: Response) => {
  const authenticated = authenticateAccessToken(req.header("authorization"));
  if (!authenticated) {
    res.setHeader("WWW-Authenticate", `Bearer resource_metadata="${publicBaseUrl}/.well-known/oauth-protected-resource", scope="concur.full_access"`);
    return res.status(401).json({ jsonrpc: "2.0", error: { code: -32001, message: "Authentication required" }, id: null });
  }
  req.auth = { token: authenticated.token, clientId: authenticated.auth.clientId, scopes: authenticated.auth.scopes, expiresAt: Math.floor(authenticated.auth.expiresAt / 1000), resource: new URL(resource), extra: { userId: authenticated.auth.userId } };
  const mcp = createConcurMcpServer();
  const transport = new StreamableHTTPServerTransport({ sessionIdGenerator: undefined });
  res.on("close", () => { void transport.close(); void mcp.close(); });
  await mcp.connect(transport);
  await transport.handleRequest(req, res, req.body);
});

const httpServer = createServer(app);
const websocketServer = new WebSocketServer({ noServer: true });
httpServer.on("upgrade", (request, socket, head) => {
  const url = new URL(request.url ?? "/", `http://${request.headers.host ?? "localhost"}`);
  if (url.pathname !== "/agent/ws") return socket.destroy();
  const credential = url.searchParams.get("token") ?? "";
  const registration = agentTokens.get(credential);
  if (!registration || registration.expiresAt <= Date.now()) return socket.destroy();
  websocketServer.handleUpgrade(request, socket, head, (ws) => websocketServer.emit("connection", ws, registration));
});

websocketServer.on("connection", (socket: WebSocket, registration: { deviceId: string; userId: string }) => {
  const device = devices.get(registration.deviceId);
  if (!device || device.userId !== registration.userId) return socket.close(1008, "unknown device");
  device.socket = socket;
  socket.on("message", (raw) => {
    const message = JSON.parse(raw.toString()) as AgentExecuteResponse | { type: "hello"; environment: EnvironmentSnapshot };
    if (message.type === "hello") { device.environment = message.environment; return; }
    if (message.type !== "result") return;
    const waiting = pending.get(message.requestId);
    if (!waiting) return;
    clearTimeout(waiting.timer);
    pending.delete(message.requestId);
    message.ok ? waiting.resolve(message.result) : waiting.reject(new Error(message.error ?? "agent execution failed"));
  });
  socket.on("close", () => { if (device.socket === socket) delete device.socket; });
});

httpServer.listen(port, host, () => process.stdout.write(`Concur listening on ${host}:${port} (public ${publicBaseUrl})\n`));
