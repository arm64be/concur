# Concur

Concur connects a ChatGPT web conversation to a user-owned machine. A local
agent makes an outbound WebSocket connection to the hosted Concur MCP server,
then prints a short-lived browser enrollment URL. The owner opens that URL,
chooses a device name, and confirms enrollment with their Concur API key.
ChatGPT can then open the enrolled device under an alias local to the current
conversation.

Concur is intentionally **informed-consent full access**. After the machine
owner accepts the local warning, paired chats can run arbitrary commands and
modify any file accessible to that operating-system user. There are no
Concur-side per-command approval prompts.

## Tools

- `concur_open_machine(device, alias)` → `connectionId` and environment data
- `concur_unpair(connection_id)`
- `concur_list_paired(connection_ids)`
- `concur_exec_command(connection_id, machine, cmd, workdir?, shell?, login?, tty?, yield_time_ms?, max_output_tokens?)`
- `concur_write_stdin(connection_id, machine, session_id, chars?, yield_time_ms?, max_output_tokens?)`
- `concur_apply_patch(connection_id, machine, patch, workdir?)`

`workdir` defaults to the directory where `concur-agent` starts, or
`agent.default_workdir` in its TOML configuration.

### Codex shell parity

The agent implements the observable Codex unified-exec contract without
launching Codex: plain pipes by default, a real PTY when `tty=true`, process
group interruption with Ctrl-C, independent exit/output tracking, bounded
head-and-tail output, Codex's noninteractive environment normalization, and
the same optional result fields. A running call contains `session_id` and omits
`exit_code`; a completed call contains `exit_code` and omits `session_id`.

The behavior was compared against OpenAI Codex commit
[`f6160ca5`](https://github.com/openai/codex/commit/f6160ca5b3da580616883e9039f0e76ad359d515).
Concur intentionally does not reproduce Codex sandbox or approval policy: the
agent's documented contract is informed-consent full access.

## Architecture

```text
ChatGPT web -> HTTPS MCP/OAuth server -> relay -> outbound agent WebSocket
```

Device enrollment happens in the browser, outside model tool calls. Opening an
enrolled device returns a random, opaque connection ID. ChatGPT must explicitly
pass that ID and its chosen machine alias on later calls. This avoids relying on
private ChatGPT request metadata and makes the conversation's machine context
visible in the tool protocol itself.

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

Edit `agent.toml`, then start `concur-agent` without arguments. Open the printed
enrollment URL, enter the API key, and choose a stable device name such as
`workstation`. In ChatGPT, ask Concur to open that device under any conversation
alias you want.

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
registers or prints an enrollment URL. Setting it to true records that consent
for unattended startup.

## ChatGPT web setup

Deploy the server behind HTTPS, then register its Streamable HTTP MCP endpoint:

```text
https://your-host.example/concur/mcp
```

Concur publishes protected-resource and OAuth authorization-server metadata.
Its authorization page accepts the Concur API key, validates it server-side,
and completes OAuth authorization code + PKCE for ChatGPT.

## Minimal Codex-derived components

Concur does not vendor or launch Codex. `crates/concur-apply-patch` contains only
the patch grammar, context matching, and filesystem mutation behavior needed by
`concur_apply_patch`. The agent shell runtime contains only the process/session,
PTY, buffering, and truncation behavior needed to match Codex unified exec. Both
are derived from the reviewed OpenAI Codex commits named in [NOTICE](NOTICE) and
remain Apache-2.0 licensed; Concur does not include the Codex agent, sandbox, or
approval engine.

## Security notes

- The agent only makes outbound connections.
- Enrollment codes expire after ten minutes, are single-use, and are submitted
  through the browser rather than exposed to a model tool.
- A machine can be enrolled only by its owner using the same API key that
  authenticated the agent.
- Machine connections use random opaque IDs and do not depend on undocumented
  ChatGPT session metadata.
- API keys are compared by SHA-256 hash and are never committed.
- OAuth codes are single-use and PKCE-verified.
- This development server keeps sessions in memory; restarting it revokes all
  tokens, pairings, and relay sessions.

## License

Concur is MIT licensed. The small Codex-derived components are Apache-2.0; see
[NOTICE](NOTICE).
