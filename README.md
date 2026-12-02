# mcp-lazy

Start stdio [MCP](https://modelcontextprotocol.io) servers only when a tool is actually called.

MCP clients such as Claude Code start every configured stdio server when a session
opens, and keep it running until the session ends. With a dozen servers, that is
hundreds of megabytes per session for tools you may never call. Each extra open
session starts all of them again.

`mcp-lazy` sits between the client and the servers:

- It answers `initialize` and the tool, prompt and resource lists from a cache,
  so the client sees every tool immediately, while nothing runs.
- On the first real request (`tools/call`, `resources/read`, ...) it starts that
  server for that session and then passes bytes through unchanged.
- After 30 minutes with no traffic and no call in flight, it stops the server
  again. The next call starts it transparently.
- When a server is updated (new binary, changed arguments, a file you name
  changed), it notices, refreshes the cache and sends
  `notifications/tools/list_changed`, so the client picks up the new tools
  without a restart.

One real measurement, 12 servers in one session:

| | before | with mcp-lazy |
|---|---|---|
| idle (no tool used) | ~1.1 GB | ~41 MB (12 × 2.7 MB connectors + one 9 MB daemon) |
| all 12 in use | ~1.1 GB | ~1.1 GB |
| extra session, idle | +1.1 GB | +32 MB |

The first call to each server is slower by its start-up time (20–200 ms here).

## How it works

```
MCP client ──stdio──▶ mcp-lazy connect figcraft ──unix socket──▶ mcp-lazy daemon ──stdio──▶ real server
(Claude Code,         (one per server entry,                     (one per user,            (one per session,
 Codex, opencode)      ~2.7 MB, std-only Rust)                    shared by all clients)     only while used)
```

- `mcp-lazy connect NAME` is what the client runs. It forwards stdin/stdout to
  the daemon over `$XDG_RUNTIME_DIR/mcp-lazy.sock`, starting the daemon if needed.
- `mcp-lazy daemon` reads `servers.json`, keeps the cache, starts and stops the
  real servers, and exits after 10 minutes without connections.
- Each client session gets its own real server process, so open documents and
  other state are never shared between sessions.
- Lazy start works per server, not per tool: calling one figcraft tool starts
  figcraft (all its tools), and nothing else.

### The cache

`~/.cache/mcp-lazy/NAME-HASH.json` holds the server's `initialize` result and its
list answers. The hash covers the command, arguments, environment, working
directory, the protocol version the client asked for, and the modification time
and size of the executable and of every `key_files` entry. When any of these
changes, the next session probes the server once: it starts it, asks for the
lists, and stops it. An open session whose server is not running sees the change
within 30 seconds.

## Install

```bash
cargo install --git https://github.com/oxakromax/mcp-lazy
```

or build from a clone with `cargo build --release` and put `target/release/mcp-lazy`
on your `PATH`. Rust 1.89 or newer. Tested on Linux; it only uses Unix sockets and
process groups, so macOS should work, but it has not been tested there.

## Configure

### 1. Define the servers

`$XDG_CONFIG_HOME/mcp-lazy/servers.json` (usually `~/.config/mcp-lazy/servers.json`):

```json
{
  "figcraft": {
    "command": "/home/me/.local/bin/figcraft-cli",
    "args": ["mcp", "--automation-read-root", "/home/me/Documents"],
    "env": {},
    "key_files": ["/home/me/.local/share/some-launcher/installed.json"],
    "idle_timeout": 1800
  }
}
```

| field | meaning |
|---|---|
| `command`, `args`, `env`, `cwd` | how to start the real server |
| `key_files` | extra files whose change means "the server was updated" (e.g. a launcher's install record when the command is a wrapper script) |
| `idle_timeout` | seconds without traffic before the real server is stopped; default 1800, `0` = keep it until the session ends |

Server names may use letters, digits, `-`, `_` and `.`.

### 2. Point your client at it

The quickest way for Claude Code is to let `mcp-lazy` move your existing user-scope
stdio servers:

```bash
mcp-lazy import claude            # shows what it would do
mcp-lazy import claude --write    # does it (backs up ~/.claude.json first)
```

`--only a,b` and `--except a,b` pick servers. Remote (http/sse) servers are left alone.
Close your Claude Code sessions before `--write`, and restart them after.

By hand, every client just runs `mcp-lazy connect NAME`:

**Claude Code**

```bash
claude mcp add --scope user figcraft -- mcp-lazy connect figcraft
```

**Codex** (`~/.codex/config.toml`)

```toml
[mcp_servers.figcraft]
command = "mcp-lazy"
args = ["connect", "figcraft"]
```

**opencode** (`opencode.json`)

```json
{
  "mcp": {
    "figcraft": { "type": "local", "command": ["mcp-lazy", "connect", "figcraft"], "enabled": true }
  }
}
```

Tested with Claude Code and opencode. Codex accepts the configuration; a full
Codex session has not been tested yet.

## Things to know

- **Stopping loses in-memory state.** When a server is stopped after
  `idle_timeout`, whatever it held in memory (an unsaved document, a login made
  inside the session) is gone; the next call starts a fresh process with the same
  `initialize`. Raise `idle_timeout`, or set it to `0`, for servers where that matters.
- **A running server is never interrupted** by an update or by the idle timer
  while a call is in flight. The new version starts the next time it is needed.
- **Adding a new server still needs a new session.** Clients open one connection
  per configured entry when a session starts; a proxy cannot make them open
  another one. Updates to existing servers do not need a restart.
- Before the real server starts, notifications from the client (for example
  `notifications/roots/list_changed`) are dropped, and `logging/setLevel` starts it.
- Everything runs as your user. The socket is created with mode `0600` inside
  `$XDG_RUNTIME_DIR`.
- Log: `~/.cache/mcp-lazy/daemon.log` (the daemon and the servers' stderr).
  When the daemon starts and the log is over 5 MB, it is moved to `daemon.log.1`.

## Environment

| variable | default | |
|---|---|---|
| `MCP_LAZY_CONFIG` | `$XDG_CONFIG_HOME/mcp-lazy/servers.json` | server definitions |
| `MCP_LAZY_DAEMON_IDLE` | `600` | seconds the daemon stays up with no connections |
| `MCP_LAZY_UPDATE_CHECK` | `30` | seconds between update checks per session |

## Development

```bash
cargo test --features test-support
```

The integration tests run the real binary against a small fake MCP server
(`src/bin/fake_server.rs`) and cover lazy start, the shared cache, idle stop
and restart, long calls outliving the idle timer, and update notifications.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
