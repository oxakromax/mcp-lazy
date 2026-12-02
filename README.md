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
curl -fsSL https://raw.githubusercontent.com/oxakromax/mcp-lazy/main/install.sh | sh   # Windows: see Install
mcp-lazy import claude            # shows which Claude Code servers it would move
mcp-lazy import claude --write    # moves them (backs up ~/.claude.json first)
```

Restart your Claude Code sessions. Your servers keep their names and tools; they
just don't run until you use them. For Codex, opencode or by hand, see
[Point your client at it](#2-point-your-client-at-it).

**Just one server, no config file?** Put `mcp-lazy run --` in front of its command
in any client:

```bash
claude mcp add --scope user filesystem -- mcp-lazy run -- npx -y @modelcontextprotocol/server-filesystem@2.4.1 ~/projects
```

Then check what is running and how much memory it takes:

```bash
mcp-lazy status
```

## Contents

- [What it does](#what-it-does)
- [How it works](#how-it-works)
- [Install](#install) · [Update](#update)
- [Configure](#configure)
- [Commands](#commands)
- [`connect` or `hub`?](#connect-or-hub)
- [The hub in detail](#the-hub-in-detail)
- [Things to know](#things-to-know) · [Security](#security)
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
- **Says why a server failed.** If a server cannot start or crashes, the client
  gets the error with a likely cause and the last lines the server wrote to
  stderr, instead of a bare "connection closed".
- **Keeps secrets out of the config.** `${VAR}` and `{file:/path}` in
  `servers.json` are filled in when the server starts.

## How it works

```
MCP client ──stdio──▶ mcp-lazy connect NAME ──local socket──▶ mcp-lazy daemon ──stdio──▶ real server
(Claude Code,         (one per server entry,                 (one per user,            (one per session,
 Codex, opencode)      ~2.7 MB, single binary)                shared by all clients)     only while used)
```

- `mcp-lazy connect NAME` is what the client runs. It forwards stdin/stdout to
  the daemon, starting the daemon if needed. On Linux and macOS that is a Unix
  socket (`$XDG_RUNTIME_DIR/mcp-lazy.sock`); on Windows, a loopback TCP port
  guarded by a per-user token (see [Security](#security)).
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

Prebuilt binaries for Linux (x86_64, aarch64; static, any distribution), macOS
(Intel, Apple silicon) and Windows (x86_64) are on the
[releases page](https://github.com/oxakromax/mcp-lazy/releases).

**Linux and macOS** (installs to `~/.local/bin`):

```bash
curl -fsSL https://raw.githubusercontent.com/oxakromax/mcp-lazy/main/install.sh | sh
```

**Windows** (PowerShell; installs to `%LOCALAPPDATA%\Programs\mcp-lazy` and adds it
to your user `PATH`):

```powershell
irm https://raw.githubusercontent.com/oxakromax/mcp-lazy/main/install.ps1 | iex
```

Both scripts check the binary against the release's `SHA256SUMS`.
`MCP_LAZY_VERSION=v0.2.0` picks a release and `MCP_LAZY_INSTALL_DIR` the folder.

**By hand:** download `mcp-lazy-<os>-<arch>` and `SHA256SUMS` from a release,
check it (`sha256sum -c --ignore-missing SHA256SUMS`, or
`Get-FileHash` on Windows), make it executable and put it on your `PATH` as
`mcp-lazy` (`mcp-lazy.exe` on Windows).

**From source** (Rust 1.89 or newer):

```bash
cargo install --git https://github.com/oxakromax/mcp-lazy
```

Linux is what mcp-lazy is used on day to day. The test suite runs on Linux,
macOS and Windows in CI.

## Update

```bash
mcp-lazy update            # install the newest release
mcp-lazy update --check    # only say whether there is one
mcp-lazy update --version v0.2.0   # a given release (also pre-releases or older ones)
```

`update` downloads the release for your platform, checks that `SHA256SUMS` is
signed by the mcp-lazy release key built into your binary (and was signed for
that very release), checks the binary's SHA-256 and that it runs, and only then
replaces the executable in one atomic step. On Windows, where a running `.exe`
cannot be overwritten, the old one is moved aside to `mcp-lazy.exe.old` and
removed later. Then it asks the daemon to hand over: the daemon stops taking new
connections and exits when its open sessions end; new sessions start the new
version. Nothing that is running is interrupted. It needs `curl`, which comes
with macOS and Windows 10 or newer.

If you installed with a package manager or into a folder you cannot write to
(such as `/usr/local/bin`), update it the way you installed it instead.

Once a day, `mcp-lazy connect` looks for a newer release in the background. If
there is one it only says so: a line on its stderr (clients keep it in their MCP
logs) and in `daemon.log`. Set `MCP_LAZY_AUTO_UPDATE=1` to have it install the
update by itself instead, or `MCP_LAZY_NO_UPDATE_CHECK=1` to turn the check off.
Setting `GITHUB_TOKEN` avoids GitHub's limit on anonymous API calls on shared
networks; it is sent only to `api.github.com`.

## Configure

### 1. Define the servers

`mcp-lazy import claude --write` writes this file for you. By hand, it lives at

| | |
|---|---|
| Linux, macOS | `$XDG_CONFIG_HOME/mcp-lazy/servers.json` (usually `~/.config/mcp-lazy/servers.json`) |
| Windows | `%APPDATA%\mcp-lazy\servers.json` |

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

**Secrets.** In `command`, `args`, `env` and `cwd`, `${NAME}` is replaced by an
environment variable and `{file:/path/to/secret}` by that file's contents (without
the trailing newline; `~/` works). Keep secret files `chmod 600`; mcp-lazy warns
in its log when other users can read one (on Windows, keep them inside your user
profile, which only you can read). A missing variable or file is reported
to the client when it connects. Write `$${` or `{{file:` for a literal `${` or
`{file:`.

```json
"github": {
  "command": "npx",
  "args": ["-y", "@modelcontextprotocol/server-github@2025.4.8"],
  "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "{file:~/.config/mcp-lazy/secrets/github}" }
}
```

Variables come from the daemon's environment, which is the environment of the
client session that started it. For values that must not depend on that, prefer
`{file:...}`.

Server names may use letters, digits, `-`, `_` and `.`. Changes to existing
entries reach open sessions without a restart; a new entry needs a new session
with `connect`, or none with [`hub`](#connect-or-hub).

On Windows, `command` is looked up like the shell does, so `"command": "npx"`
finds `npx.cmd`; `"cmd", ["/c", "npx", ...]` works as well. Use `\\` or `/` in
JSON paths.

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

## Commands

| command | what it does |
|---|---|
| `mcp-lazy connect NAME` | what your client runs for the `servers.json` entry `NAME` |
| `mcp-lazy run [--idle-timeout SECS] [--] COMMAND [ARGS...]` | the same for a server written right in the client's config, without `servers.json` |
| `mcp-lazy hub [--only a,b] [--except a,b]` | one client entry for many servers; see [below](#connect-or-hub) |
| `mcp-lazy status [--json]` | the daemon, every open connection, and each server's state, PID, memory and idle time |
| `mcp-lazy warmup [--force] [NAME...]` | probes servers now so the first session after an install or update does not wait; `--force` probes even when cached |
| `mcp-lazy import claude [--write]` | moves Claude Code's stdio servers to `connect` entries |
| `mcp-lazy daemon` | the shared daemon; started for you by the other commands |

**`run`** passes the client's whole environment and working directory to the
server, the way the client would have started it, so servers that read
`GITHUB_TOKEN` from the client's `env` block or work on "the current project"
keep working. The cache entry depends on the command, its arguments and the
working directory, not on the environment. Updates are noticed as for `connect`,
but there is no `servers.json` entry to change: edit the client's config instead.

**`status`** looks like this:

```
mcp-lazy daemon 0.2.0 · pid 48113 · up 2h 05m · 14 connections

KIND     SERVER                         STATE     PID     MEMORY    IDLE    CALLS
connect  gridcraft                      running   51022   9.4 MB    1m 12s  0
run      run-npx-7a58e8d6 (npx -y ...)  running   51190   86.2 MB   12s     1
connect  effectcraft                    sleeping  -       -         -       -
...

2 of 14 servers running, 95.6 MB in total.
```

Memory includes the server's child processes (an `npx` server is mostly its
`node` child). It is read from `/proc`, so it shows `-` on systems without it.

**`warmup`** uses the protocol versions your clients have asked for before
(remembered in the cache directory), or a current default on a fresh install.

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
- Log: `~/.cache/mcp-lazy/daemon.log` (`%LOCALAPPDATA%\mcp-lazy\daemon.log` on
  Windows); see [Troubleshooting](#troubleshooting).

### Security

Everything runs as your user, and only your user can talk to the daemon:

- **Linux, macOS:** the socket is created with mode `0600` inside
  `$XDG_RUNTIME_DIR` (or a `0700` folder in the temp dir).
- **Windows:** the daemon listens on `127.0.0.1` on a port the system picks and
  writes `PORT TOKEN` to `%LOCALAPPDATA%\mcp-lazy\run\mcp-lazy.endpoint`, a
  folder only you (and administrators) can read. Every connection must send that
  random 256-bit token first, or it is dropped. Other users of the machine can
  see the port but cannot use it.
- **Updates** trust the release key built into the binary, not the download
  channel; see [Update](#update).

## Troubleshooting

**Where is the log?** `~/.cache/mcp-lazy/daemon.log` (on Windows
`%LOCALAPPDATA%\mcp-lazy\daemon.log`) has the daemon's messages
and every server's stderr. When the daemon starts and the log is over 5 MB, it is
moved to `daemon.log.1`.

**A server fails to connect.** The client shows mcp-lazy's error, with a likely
cause and the server's last stderr lines. `mcp-lazy warmup NAME` shows the same
from the terminal. The log has every line, prefixed with the server's name.

**I upgraded mcp-lazy and nothing changed.** `mcp-lazy update` hands over to the
new version by itself. After any other kind of upgrade (or from a version older
than 0.2.0), a daemon that is still running is the old version until it exits
(10 minutes after its last connection). Stop it to use the new one right away;
open sessions then need a restart:

```bash
pkill -f 'mcp-lazy daemon'                                   # Linux, macOS
Get-Process mcp-lazy | Stop-Process                          # Windows (PowerShell)
```

An old daemon does not know `hub` and closes such connections.

**The connection takes 15 seconds and then fails.** On Linux and macOS, the socket
path (`$XDG_RUNTIME_DIR/mcp-lazy.sock`) must be shorter than 108 bytes (104 on
macOS). Point `XDG_RUNTIME_DIR` at a shorter directory. On Windows, check that
nothing blocks connections to `127.0.0.1`.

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

On Windows: `Get-Process mcp-lazy | Stop-Process`, then optionally remove
`%APPDATA%\mcp-lazy` and `%LOCALAPPDATA%\mcp-lazy`.

## Environment

| variable | default | |
|---|---|---|
| `MCP_LAZY_CONFIG` | `$XDG_CONFIG_HOME/mcp-lazy/servers.json` | server definitions |
| `MCP_LAZY_DAEMON_IDLE` | `600` | seconds the daemon stays up with no connections |
| `MCP_LAZY_UPDATE_CHECK` | `30` | seconds between checks for updated servers, per session |
| `MCP_LAZY_NO_UPDATE_CHECK` | unset | `1` turns off the daily check for a new mcp-lazy release |
| `MCP_LAZY_AUTO_UPDATE` | unset | `1` installs a new release by itself instead of only saying so |
| `MCP_LAZY_TRANSPORT` | `unix` (Windows: `tcp`) | `tcp` uses the Windows transport on Linux/macOS too (for testing) |

## Development

```bash
cargo test --features test-support
```

The integration tests run the real binary against a small fake MCP server
(`src/bin/fake_server.rs`). They cover lazy start, the shared cache, idle stop
and restart, long calls outliving the idle timer, update notifications, `run`
with the client's environment, secret expansion, errors from crashing or missing
servers, `status` and `warmup`; and, for the hub, routing by prefix, each server
starting on its own first call, prompt and resource prefixes, `--only`/`--except`,
and servers added and removed while a session is open;
both transports, the daemon hand-over, and `mcp-lazy update` against a local fake
release signed with a test key (good, forged and replayed signatures). CI runs
`cargo fmt --check`, `cargo clippy` and the tests on Linux, macOS and Windows,
plus a build with the minimum Rust version.

### Publishing a release

1. Set `version` in `Cargo.toml` (for example `0.2.0`, or `0.2.0-rc.1` for a
   pre-release), commit, and push to `main`.
2. Tag that commit and push the tag:

   ```bash
   git tag v0.2.0 && git push origin v0.2.0
   ```

The [release workflow](.github/workflows/release.yml) checks the tag matches
`Cargo.toml`, builds the five binaries, writes `SHA256SUMS`, signs it with the
minisign key in the `MINISIGN_SECRET_KEY` repository secret (trusted comment
`mcp-lazy vX.Y.Z`), refuses to publish if that key is not the one in
`src/update.rs`, and creates the GitHub release (a pre-release when the tag has a
`-`). Then it installs the release with `install.sh` / `install.ps1` on Linux,
macOS and Windows and runs `mcp-lazy update --force` on each, so a broken
release shows up at once.

The public key is in `src/update.rs` and `install.sh`. A new key needs a release
of a binary that trusts it before it can sign anything.

Why a workflow of its own rather than `cargo-dist`: cargo-dist brings installers
and an updater, but the updater is a separate program (or library) with its own
HTTP and TLS stack, and the generated workflow is meant to be regenerated rather
than edited by hand. Here the release is one short workflow, `update` lives in
the same binary and adds two small dependencies (`minisign-verify`, `getrandom`),
and every release is signed with a key the binary itself checks.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
