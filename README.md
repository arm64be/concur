# Concur

Concur connects a ChatGPT web conversation to a user-owned machine. A local
agent makes an outbound WebSocket connection to the hosted Concur MCP server,
then a short-lived code pairs that machine to one ChatGPT conversation under an
alias.

Concur is intentionally **informed-consent full access**. After the machine
owner accepts the local warning, paired chats can run arbitrary commands and
modify any file accessible to that operating-system user. There are no
Concur-side per-command approval prompts.

## Tools

- `concur_pair(code, alias)`
- `concur_unpair(alias)`
- `concur_list_paired()`
- `concur_exec_command(machine, cmd, workdir?, shell?, login?, tty?, yield_time_ms?, max_output_tokens?)`
- `concur_write_stdin(machine, session_id, chars?, yield_time_ms?, max_output_tokens?)`
- `concur_apply_patch(machine, patch, workdir?)`

`workdir` defaults to the directory where `concur-agent` starts, or the value
passed with `--cwd`.

## Architecture

```text
ChatGPT web -> HTTPS MCP/OAuth server -> relay -> outbound agent WebSocket
```

Chat-scoped aliases use ChatGPT's `openai/session` MCP request metadata. The
binding key is `(authenticated Concur user, ChatGPT session, alias)`, so an
alias in one conversation does not leak into another.

Users manage one Concur API key. The same key authenticates owned agents and is
entered into the OAuth authorization page. The OAuth service exchanges it for
short-lived ChatGPT access and refresh tokens; the raw key is never returned to
ChatGPT.

## Development

Requirements: Node.js 22 or newer, npm, and Codex CLI for the exact
`apply_patch` runtime.

```sh
git clone --recurse-submodules https://github.com/arm64be/concur.git
cd concur
npm install
npm test
```

Create an API key and its server-side hash:

```sh
openssl rand -hex 32
printf '%s' 'the-generated-key' | sha256sum
```

Put only the SHA-256 hash in the server environment. Start the server:

```sh
CONCUR_API_KEY_SHA256=... \
CONCUR_USER_ID=local-user \
PUBLIC_BASE_URL=http://127.0.0.1:8791 \
npm run start:server
```

Start an agent from the directory that should become its default working
directory:

```sh
CONCUR_SERVER=http://127.0.0.1:8791 \
CONCUR_API_KEY=... \
npm run start:agent
```

The first run explains the full-access implications and requires an exact
confirmation phrase before it registers or prints a pairing code.

## ChatGPT web setup

Deploy the server behind HTTPS, then register its Streamable HTTP MCP endpoint:

```text
https://your-host.example/concur/mcp
```

Concur publishes protected-resource and OAuth authorization-server metadata.
Its authorization page accepts the Concur API key, validates it server-side,
and completes OAuth authorization code + PKCE for ChatGPT.

## Codex vendoring

`vendor/openai-codex` is pinned to a reviewed upstream commit. The Concur agent
invokes Codex's standalone `--codex-run-as-apply-patch` entry point without
starting or resuming a Codex thread. Tool schemas and interactive command
session behavior mirror the corresponding Codex tools under `concur_*` names.

Update the pinned source deliberately:

```sh
git submodule update --remote vendor/openai-codex
npm test
```

The vendored project remains Apache-2.0 licensed. See its `LICENSE` and
`NOTICE` files.

## Security notes

- The agent only makes outbound connections.
- Pairing codes expire after ten minutes and are single-use.
- A machine can pair only to a ChatGPT connection authenticated as its owner.
- API keys are compared by SHA-256 hash and are never committed.
- OAuth codes are single-use and PKCE-verified.
- This development server keeps sessions in memory; restarting it revokes all
  tokens, pairings, and relay sessions.

## License

Concur is MIT licensed. The pinned OpenAI Codex source retains its Apache-2.0
license and notices.
