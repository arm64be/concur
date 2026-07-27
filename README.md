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

`workdir` defaults to the directory where `concur-agent` starts, or
`agent.default_workdir` in its TOML configuration.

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

Requirements: a current stable Rust toolchain.

```sh
git clone https://github.com/arm64be/concur.git
cd concur
cargo test --workspace
cargo build --workspace && python tests/e2e.py
```

## Install the agent

Install the latest agent directly from GitHub:

```sh
cargo install --git https://github.com/arm64be/concur.git concur-agent
```

Create its default configuration:

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/concur"
curl -fsSL https://raw.githubusercontent.com/arm64be/concur/main/config/concur-agent.example.toml \
  -o "${XDG_CONFIG_HOME:-$HOME/.config}/concur/agent.toml"
```

Edit `agent.toml`, then start `concur-agent` without arguments.

## Configuration locations

`--config /path/to/file.toml` always takes precedence. Without it, each binary
uses the first existing file below, in order:

1. `$XDG_CONFIG_HOME/concur/agent.toml` or `server.toml`
2. `$XDG_CONFIG_DIR/concur/agent.toml` or `server.toml`
3. `$HOME/.config/concur/agent.toml` or `server.toml`
4. Each `$XDG_CONFIG_DIRS` entry under `concur/`, defaulting to `/etc/xdg`
5. `concur-agent.toml` or `concur-server.toml` in the current directory

`XDG_CONFIG_DIR` is supported as a convenient singular override; the standard
XDG variables are supported alongside it.

Create an API key and its server-side hash:

```sh
openssl rand -hex 32
printf '%s' 'the-generated-key' | sha256sum
```

Copy the example TOML files and fill in their values:

```sh
cp config/concur-server.example.toml concur-server.toml
cp config/concur-agent.example.toml concur-agent.toml
```

Build and start the server and agent:

```sh
cargo build --release --workspace
./target/release/concur-server --config concur-server.toml
./target/release/concur-agent --config concur-agent.toml
```

The agent defaults to the directory where it starts unless
`agent.default_workdir` is set. When `agent.informed_consent` is false, startup
explains the implications and requires the exact confirmation phrase before it
registers or prints a pairing code. Setting it to true records that consent for
unattended startup.

## ChatGPT web setup

Deploy the server behind HTTPS, then register its Streamable HTTP MCP endpoint:

```text
https://your-host.example/concur/mcp
```

Concur publishes protected-resource and OAuth authorization-server metadata.
Its authorization page accepts the Concur API key, validates it server-side,
and completes OAuth authorization code + PKCE for ChatGPT.

## Minimal Codex-derived patch component

Concur does not vendor or launch Codex. `crates/concur-apply-patch` contains only
the patch grammar, context matching, and filesystem mutation behavior needed by
`concur_apply_patch`. It is derived from the reviewed OpenAI Codex commit named
in [NOTICE](NOTICE) and remains Apache-2.0 licensed. Everything else is native
Concur Rust code.

## Security notes

- The agent only makes outbound connections.
- Pairing codes expire after ten minutes and are single-use.
- A machine can pair only to a ChatGPT connection authenticated as its owner.
- API keys are compared by SHA-256 hash and are never committed.
- OAuth codes are single-use and PKCE-verified.
- This development server keeps sessions in memory; restarting it revokes all
  tokens, pairings, and relay sessions.

## License

Concur is MIT licensed. The small Codex-derived patch crate is Apache-2.0; see
[NOTICE](NOTICE).
