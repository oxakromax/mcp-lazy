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
MCP client ──stdio──▶ mcp-lazy connect NAME ──unix socket──▶ mcp-lazy daemon ──stdio──▶ real server
(Claude Code,         (one per server entry,                 (one per user,            (one per session,
 Codex, opencode)      ~2.7 MB, std-only Rust)                shared by all clients)     only while used)
```

- `mcp-lazy connect NAME` is what the client runs. It forwards stdin/stdout to
  the daemon over `$XDG_RUNTIME_DIR/mcp-lazy.sock`, starting the daemon if needed.
- `mcp-lazy daemon` reads `servers.json`, keeps the cache, starts and stops the
  real servers, and exits after 10 minutes without connections.
- Each client session gets its own real server process, so open documents and
  other state are never shared between sessions.
- Lazy start works per server, not per tool: calling one tool of a server starts
  that server (all its tools), and nothing else.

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

Any stdio MCP server works: whatever you would put in your client's `command` and
`args` goes here instead.

```json
{
  "filesystem": {
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-filesystem@2.4.1", "/home/me/projects"]
  },
  "git": {
    "command": "uvx",
    "args": ["mcp-server-git==2026.11.27"],
    "idle_timeout": 0
  },
  "my-tool": {
    "command": "/opt/my-tool/bin/my-tool-mcp",
    "args": ["--stdio"],
    "env": { "MY_TOOL_TOKEN": "..." },
    "cwd": "/opt/my-tool",
    "key_files": ["/opt/my-tool/VERSION"],
    "idle_timeout": 600
  }
}
```

| field | meaning |
|---|---|
| `command`, `args`, `env`, `cwd` | how to start the real server |
| `key_files` | extra files whose change means "the server was updated", for when the command itself does not change (a wrapper script, a launcher, an install record) |
| `idle_timeout` | seconds without traffic before the real server is stopped; default 1800, `0` = keep it until the session ends |

Server names may use letters, digits, `-`, `_` and `.`.

**Package runners (`npx`, `uvx`, ...).** mcp-lazy can only notice an update when
something in the key changes. With an unpinned package (`npx -y some-server`) the
runner may fetch a newer version while the key stays the same, so the cached tool
list can lag behind. Pin the version in `args`, as above, and bump it to update;
or list a file in `key_files` that changes when you upgrade.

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
claude mcp add --scope user filesystem -- mcp-lazy connect filesystem
```

**Codex** (`~/.codex/config.toml`)

```toml
[mcp_servers.filesystem]
command = "mcp-lazy"
args = ["connect", "filesystem"]
```

**opencode** (`opencode.json`)

```json
{
  "mcp": {
    "filesystem": { "type": "local", "command": ["mcp-lazy", "connect", "filesystem"], "enabled": true }
  }
}
```

Tested with Claude Code and opencode. Codex accepts the configuration; a full
Codex session has not been tested yet.

### Optional: one entry for every server (`mcp-lazy hub`)

`connect` keeps each server a separate entry with its own tool names, which is
what clients expect. Its limit is that a server added to `servers.json` only
shows up in sessions started afterwards. If you would rather add servers without
restarting sessions, configure a single hub entry instead (or as well):

```bash
claude mcp add --scope user hub -- mcp-lazy hub                 # every server
claude mcp add --scope user hub -- mcp-lazy hub --only a,b      # just these
claude mcp add --scope user hub -- mcp-lazy hub --except big    # all but these
```

(Codex: `command = "mcp-lazy"`, `args = ["hub"]`; opencode: `["mcp-lazy", "hub"]`.)

The hub is one MCP server that offers the tools of all the selected servers:

- **Names get a prefix.** A tool or prompt is called `SERVER__NAME`:
  `filesystem__read_file` is `read_file` of `filesystem`. Characters other than
  letters, digits, `_` and `-` in the server name become `_` in the prefix. The
  client sees the hub's entry name too, e.g. `mcp__hub__filesystem__read_file`
  in Claude Code, so long names get longer; some clients cap tool names at 64
  characters.
- **Resource URIs get a prefix too**: `file:///home/me/notes.md` from `filesystem`
  becomes `mcp-lazy://filesystem/file:///home/me/notes.md`, and URI templates the same way, so
  a filled-in template still routes to its server. `resources/read`,
  `resources/subscribe` and completions are routed by that prefix and reach the
  server with its own URI. URIs in answers (`resources/read` contents, resource
  links and embedded resources in tool results and prompts,
  `notifications/resources/updated`) are given the prefix on the way back.
- **Instructions are merged.** The hub's `instructions` start with a paragraph
  explaining the prefixes, followed by each server's own instructions under a
  `## SERVER` heading, in name order. Servers without instructions get no
  section. A client reads instructions once per session, so the instructions of
  a server added later appear in the next session (its tools appear right away).
- **Lazy, per server.** Lists come from the same cache as `connect`. A call
  starts only the server it belongs to, for this session, and that server stops
  after its own `idle_timeout`.
- **Added, removed and updated servers** are picked up within
  `MCP_LAZY_UPDATE_CHECK` seconds (30 by default) and announced with
  `notifications/tools/list_changed` (and the prompts/resources equivalents). A
  removed server that is answering a call finishes it and then stops. A running
  server is never restarted for an update; the new version starts the next time
  it is needed.
- Lists are returned whole (no pagination). While a server runs, its part of a
  list is asked from it, so servers whose tools change at run time stay correct.
- Requests a server sends to the client (sampling, roots, elicitation) get a hub
  id so two servers cannot clash, and the answer goes back to the right server.

## Things to know

- **Stopping loses in-memory state.** When a server is stopped after
  `idle_timeout`, whatever it held in memory (an unsaved document, a login made
  inside the session) is gone; the next call starts a fresh process with the same
  `initialize`. Raise `idle_timeout`, or set it to `0`, for servers where that matters.
- **A running server is never interrupted** by an update or by the idle timer
  while a call is in flight. The new version starts the next time it is needed.
- **With `connect`, adding a new server still needs a new session.** Clients open
  one connection per configured entry when a session starts; a proxy cannot make
  them open another one. Updates to existing servers do not need a restart. The
  hub (above) avoids this at the cost of prefixed tool names.
- **After upgrading mcp-lazy**, a daemon that is still running is the old
  version until it exits (10 minutes after its last connection). Stop it
  (`pkill -f 'mcp-lazy daemon'`) to use the new one right away; an old daemon
  does not know `hub` and closes the connection.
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
and restart, long calls outliving the idle timer, and update notifications; and
for the hub: routing by prefix, each server starting on its own first call,
prompt and resource prefixes, `--only`/`--except`, and servers added and removed
while a session is open.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
