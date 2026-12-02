<p align="center">
  <img src="assets/logo.svg" width="148" alt="mcp-lazy logo: a sleeping plug">
</p>

<h1 align="center">mcp-lazy</h1>

<p align="center">
  <b>Start stdio <a href="https://modelcontextprotocol.io">MCP</a> servers only when a tool is actually called.</b><br>
  Every tool shows up right away. The server behind it starts on first use and goes back to sleep when idle.
</p>

<p align="center">
  <a href="#license"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue"></a>
  <img alt="Rust 1.89+" src="https://img.shields.io/badge/rust-1.89%2B-orange">
  <img alt="Works with Claude Code, Codex and opencode" src="https://img.shields.io/badge/clients-Claude%20Code%20%C2%B7%20Codex%20%C2%B7%20opencode-5eead4">
</p>

---

## Why

MCP clients such as Claude Code start **every** configured stdio server when a
session opens and keep it running until the session ends. With a dozen servers
that is hundreds of megabytes per session for tools you may never call, and every
extra open session starts all of them again.

Measured with 12 real servers:

| | without mcp-lazy | with mcp-lazy |
|---|---|---|
| one session, no tool used yet | ~1.1 GB | **~41 MB** (12 × 2.7 MB connectors + one 9 MB daemon) |
| one session, all 12 servers used | ~1.1 GB | ~1.1 GB |
| each extra idle session | +1.1 GB | **+32 MB** |

The price: the first call to a server waits for it to start (20–200 ms here).

## Quick start

```bash
cargo install --git https://github.com/oxakromax/mcp-lazy
mcp-lazy import claude            # shows which Claude Code servers it would move
mcp-lazy import claude --write    # moves them (backs up ~/.claude.json first)
```

Restart your Claude Code sessions. Your servers keep their names and tools; they
just don't run until you use them. For Codex, opencode or by hand, see
[Point your client at it](#2-point-your-client-at-it).

## Contents

- [What it does](#what-it-does)
- [How it works](#how-it-works)
- [Install](#install)
- [Configure](#configure)
- [`connect` or `hub`?](#connect-or-hub)
- [The hub in detail](#the-hub-in-detail)
- [Things to know](#things-to-know)
- [Troubleshooting](#troubleshooting)
- [Going back](#going-back)
- [Environment](#environment) · [Development](#development) · [License](#license)

## What it does

- **Lists without running anything.** `initialize` and the tool, prompt and
  resource lists are answered from a cache, so the client sees every tool at once.
- **Starts on first use.** The first real request (`tools/call`, `resources/read`,
  ...) starts that server, for that session, and from then on bytes pass through
  unchanged.
- **Sleeps when idle.** After 30 minutes with no traffic and no call in flight
  the server is stopped. Any call renews the timer, and the next call after a stop
  starts it again transparently.
- **Picks up updates live.** A new binary, changed arguments or a changed file you
  name is noticed within 30 seconds and announced with
  `notifications/tools/list_changed`, so open sessions get the new tools.
- **Can add servers live**, too, with the optional [`hub`](#connect-or-hub) entry.

## How it works

```
MCP client ──stdio──▶ mcp-lazy connect NAME ──unix socket──▶ mcp-lazy daemon ──stdio──▶ real server
(Claude Code,         (one per server entry,                 (one per user,            (one per session,
 Codex, opencode)      ~2.7 MB, std-only Rust)                shared by all clients)     only while used)
```

- `mcp-lazy connect NAME` is what the client runs. It forwards stdin/stdout to
  the daemon over `$XDG_RUNTIME_DIR/mcp-lazy.sock`, starting the daemon if needed.
- `mcp-lazy daemon` reads `servers.json`, keeps the cache, starts and stops the
  real servers, and exits 10 minutes after its last connection closes.
- Each client session gets its own real server process, so open documents and
  other state are never shared between sessions.
- Lazy start works per server, not per tool: calling one tool of a server starts
  that server (with all its tools), and nothing else.

### The cache

`~/.cache/mcp-lazy/NAME-HASH.json` holds the server's `initialize` result and its
list answers. The hash covers the command, arguments, environment, working
directory, the protocol version the client asked for, and the modification time
and size of the executable and of every `key_files` entry. When any of these
changes, the server is probed once (started, asked for its lists, stopped). An
open session whose server is not running sees the change within 30 seconds.

## Install

```bash
cargo install --git https://github.com/oxakromax/mcp-lazy
```

Or build a clone with `cargo build --release` and put `target/release/mcp-lazy`
on your `PATH`. Needs Rust 1.89 or newer and has one dependency (`serde_json`).

Tested on Linux. It only uses Unix sockets and process groups, so macOS should
work, but it has not been tested there yet. Windows is not supported yet.

## Configure

### 1. Define the servers

`mcp-lazy import claude --write` writes this file for you. By hand, it lives at
`$XDG_CONFIG_HOME/mcp-lazy/servers.json` (usually `~/.config/mcp-lazy/servers.json`).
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
| `idle_timeout` | seconds without traffic before the real server is stopped; default `1800`; `0` keeps it until the session ends |

Server names may use letters, digits, `-`, `_` and `.`. Changes to existing
entries reach open sessions without a restart; a new entry needs a new session
with `connect`, or none with [`hub`](#connect-or-hub).

> **Package runners (`npx`, `uvx`, ...).** mcp-lazy notices an update only when
> something in the cache key changes. With an unpinned package (`npx -y some-server`)
> the runner may fetch a newer version while the key stays the same, so the cached
> tool list can lag behind. Pin the version in `args`, as above, and bump it to
> update, or name a file in `key_files` that changes when you upgrade.

### 2. Point your client at it

`mcp-lazy import claude` does this for Claude Code's user-scope stdio servers.
`--only a,b` and `--except a,b` pick servers; remote (http/sse) servers are left
alone. Close your Claude Code sessions before `--write` and restart them after.

By hand, every client runs `mcp-lazy connect NAME`:

<details open>
<summary><b>Claude Code</b></summary>

```bash
claude mcp add --scope user filesystem -- mcp-lazy connect filesystem
```
</details>

<details>
<summary><b>Codex</b> (<code>~/.codex/config.toml</code>)</summary>

```toml
[mcp_servers.filesystem]
command = "mcp-lazy"
args = ["connect", "filesystem"]
```
</details>

<details>
<summary><b>opencode</b> (<code>opencode.json</code>)</summary>

```json
{
  "mcp": {
    "filesystem": { "type": "local", "command": ["mcp-lazy", "connect", "filesystem"], "enabled": true }
  }
}
```
</details>

| client | `connect` | `hub` |
|---|---|---|
| Claude Code | tested | tested, including a server added mid-session |
| opencode | tested | not tested yet |
| Codex | configuration accepted; session not tested yet | not tested yet |

## `connect` or `hub`?

| | `mcp-lazy connect NAME` (default) | `mcp-lazy hub` (optional) |
|---|---|---|
| entries in your client | one per server | one for all of them |
| tool names | unchanged | `SERVER__TOOL` |
| a server **added** to `servers.json` | appears in the next session | appears in open sessions within ~30 s |
| a server **updated** | open sessions get the new tools | open sessions get the new tools |
| lazy start and idle stop | per server | per server |

Use `connect` when tool names matter (existing prompts, allow-lists). Use `hub`
when you add servers often and don't want to restart sessions. You can use both.

```bash
claude mcp add --scope user hub -- mcp-lazy hub                 # every server
claude mcp add --scope user hub -- mcp-lazy hub --only a,b      # just these
claude mcp add --scope user hub -- mcp-lazy hub --except big    # all but these
```

(Codex: `command = "mcp-lazy"`, `args = ["hub"]`; opencode: `["mcp-lazy", "hub"]`.)

## The hub in detail

- **Names get a prefix.** A tool or prompt is called `SERVER__NAME`:
  `filesystem__read_file` is `read_file` of `filesystem`. Characters other than
  letters, digits, `_` and `-` in the server name become `_`. The client adds the
  hub's own entry name too (`mcp__hub__filesystem__read_file` in Claude Code), and
  some clients cap tool names at 64 characters.
- **Resource URIs get a prefix too**: `file:///home/me/notes.md` from `filesystem`
  becomes `mcp-lazy://filesystem/file:///home/me/notes.md`, and URI templates the
  same way, so a filled-in template still routes to its server. `resources/read`,
  `resources/subscribe` and completions are routed by that prefix and reach the
  server with its own URI. URIs in answers (resource contents, resource links and
  embedded resources in tool results and prompts,
  `notifications/resources/updated`) get the prefix on the way back.
- **Instructions are merged.** The hub's `instructions` start with a paragraph
  explaining the prefixes, followed by each server's own instructions under a
  `## SERVER` heading, in name order. A client reads instructions once per
  session, so the instructions of a server added later appear in the next
  session; its tools appear right away.
- **Lazy, per server.** Lists come from the same cache as `connect`. A call starts
  only the server it belongs to, for this session, and that server stops after
  its own `idle_timeout`.
- **Added, removed and updated servers** are picked up within
  `MCP_LAZY_UPDATE_CHECK` seconds (30 by default) and announced with
  `notifications/tools/list_changed` (and the prompts/resources equivalents). A
  removed server that is answering a call finishes it first.
- Lists are returned whole (no pagination). While a server runs, its part of a
  list is asked from it, so servers whose tools change at run time stay correct.
- Requests a server sends to the client (sampling, roots, elicitation) get a hub
  id, so two servers cannot clash, and the answer goes back to the right server.

## Things to know

- **Stopping loses in-memory state.** When a server is stopped after
  `idle_timeout`, whatever it held in memory (an unsaved document, a login made
  inside the session) is gone; the next call starts a fresh process with the same
  `initialize`. Raise `idle_timeout`, or set it to `0`, for servers where that matters.
- **A running server is never interrupted** by an update or by the idle timer
  while a call is in flight. A new version starts the next time it is needed.
- **With `connect`, a new server needs a new session.** Clients open one
  connection per configured entry when a session starts, and a proxy cannot make
  them open another. The hub avoids this at the cost of prefixed names.
- Before the real server starts, notifications from the client (for example
  `notifications/roots/list_changed`) are dropped, and `logging/setLevel` starts it.
- Everything runs as your user. The socket is created with mode `0600` inside
  `$XDG_RUNTIME_DIR`.

## Troubleshooting

**Where is the log?** `~/.cache/mcp-lazy/daemon.log` has the daemon's messages
and every server's stderr. When the daemon starts and the log is over 5 MB, it is
moved to `daemon.log.1`.

**A server fails to connect.** Look in the log for its name. The usual causes are
a name missing from `servers.json`, a `command` that is not found, or a server
that crashes on start. Run the command from `servers.json` by hand to see its error.

**I upgraded mcp-lazy and nothing changed.** A daemon that is still running is
the old version until it exits (10 minutes after its last connection). Stop it
to use the new one right away; open sessions then need a restart:

```bash
pkill -f 'mcp-lazy daemon'
```

An old daemon does not know `hub` and closes such connections.

**The connection takes 15 seconds and then fails.** The socket path
(`$XDG_RUNTIME_DIR/mcp-lazy.sock`) must be shorter than 108 bytes, a Unix limit.
Point `XDG_RUNTIME_DIR` at a shorter directory.

**The tool list is out of date.** See the note on package runners under
[Define the servers](#1-define-the-servers). Deleting `~/.cache/mcp-lazy/*.json`
forces a fresh probe the next time each server is listed.

## Going back

`mcp-lazy import claude --write` saves the previous file as
`~/.claude.json.bak-mcp-lazy-<date>`. To undo it, close Claude Code, copy that
backup over `~/.claude.json`, and stop the daemon:

```bash
pkill -f 'mcp-lazy daemon'
rm -rf ~/.config/mcp-lazy ~/.cache/mcp-lazy   # optional: remove its files
```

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
(`src/bin/fake_server.rs`). They cover lazy start, the shared cache, idle stop
and restart, long calls outliving the idle timer and update notifications, and,
for the hub, routing by prefix, each server starting on its own first call,
prompt and resource prefixes, `--only`/`--except`, and servers added and removed
while a session is open.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
