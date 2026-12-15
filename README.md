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
  <img alt="Works with Claude Code, Codex, Gemini CLI, opencode, Cursor, VS Code, Antigravity and Windsurf" src="https://img.shields.io/badge/clients-Claude%20Code%20%C2%B7%20Codex%20%C2%B7%20Gemini%20CLI%20%C2%B7%20opencode%20%C2%B7%20Cursor%20%C2%B7%20VS%20Code%20%C2%B7%20Antigravity%20%C2%B7%20Windsurf-5eead4">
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
mcp-lazy auto-import claude       # optional: also move servers you add later
```

`gemini`, `opencode`, `cursor`, `vscode`, `antigravity` and `windsurf` work the
same way in place of `claude`.

Restart your sessions (in an editor: reload the window). Your servers keep their
names and tools; they just don't run until you use them. For Codex, Zed, Cline or
by hand, see [Point your client at it](#2-point-your-client-at-it).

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
- [Server lifetime](#server-lifetime) · [Shared servers](#shared-servers)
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
(Claude Code,         (one per server entry,                 (one per user and         (one per session,
 Codex, opencode)      ~2.7 MB, single binary)                servers.json, shared       only while used)
                                                              by all clients)
```

- `mcp-lazy connect NAME` is what the client runs. It forwards stdin/stdout to
  the daemon, starting the daemon if needed. On Linux and macOS that is a Unix
  socket (`$XDG_RUNTIME_DIR/mcp-lazy.sock`); on Windows, a loopback TCP port
  guarded by a per-user token (see [Security](#security)). A client that uses
  another `servers.json` (`MCP_LAZY_CONFIG`, or `XDG_CONFIG_HOME`) gets a daemon
  of its own, at `mcp-lazy-HASH.sock`, so it is never served from someone
  else's file.
- `mcp-lazy daemon` reads `servers.json`, keeps the cache, starts and stops the
  real servers, and exits 10 minutes after its last connection closes. It runs
  in your home directory; a server without `cwd` starts in the directory of the
  session that uses it.
- Each client session gets its own real server process, so open documents and
  other state are never shared between sessions, unless you mark a server
  [`shared`](#shared-servers).
- Lazy start works per server, not per tool: calling one tool of a server starts
  that server (with all its tools), and nothing else.

### The cache

`~/.cache/mcp-lazy/NAME-HASH-PROTOCOL.json` holds the server's `initialize` result
and its list answers. The first hash covers the command, arguments, environment,
`cwd` (not the session's own directory: sessions from any project share one
entry), and the modification time and size of the executable and of every
`key_files` entry; the second, the protocol version the client asked for, so
clients that speak different versions each keep their own entry. When any of these
changes, the server is probed once (started, asked for its lists, stopped), and
the entries for its old settings are removed. An open session whose server is not
running sees the change within 30 seconds. A server that fails to start is not probed again
by these checks for 30 seconds, then 1, 2, 4 minutes and so on (at most 30); a new
session, a call that needs the server, and `mcp-lazy warmup` try again at once.

## Install

Prebuilt binaries for Linux (x86_64, aarch64; static, any distribution), macOS
(Intel, Apple silicon) and Windows (x86_64, ARM64) are on the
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

Both scripts check the binary against the release's `SHA256SUMS` and pick the
build for your machine's architecture; on ARM64 Windows, `mcp-lazy update` also
moves an x86_64 install (which runs emulated) to the native build.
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

or wherever `MCP_LAZY_CONFIG` says. Clients may use different files: each file
gets its own daemon, and `status`, `keep`, `stop` and `update` act on the daemon
of the file they would use themselves.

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
| `command`, `args`, `env` | how to start the real server |
| `capture_stderr` | Set to `false` to discard this server's stderr at launch if it may contain sensitive data. This removes stderr from logs and error replies, including hints based on it. Defaults to `true`. |
| `cwd` | the directory it starts in. Without it, a server starts where the client session that uses it was opened (the directory the client ran `mcp-lazy connect` or `hub` in), as the client itself would have started it; a [`shared`](#shared-servers) server, which serves sessions from anywhere, starts in your home directory |
| `key_files` | extra files whose change means "the server was updated", for when the command itself does not change (a wrapper script, a launcher, an install record) |
| `idle_timeout` | seconds without traffic before the real server is stopped; default `1800`; `0` keeps it until the session ends |
| `lifetime_tool` | adds the [`mcp_lazy_lifetime`](#server-lifetime) tool, so the agent can keep this server up longer or stop it when done; default `true`, `false` leaves it out |
| `shared` | `true` runs one process for every session that uses this server, instead of one per session; only for servers that keep no state between calls. See [Shared servers](#shared-servers); default `false` |

**Secrets.** In `command`, `args`, `env` and `cwd`, `${NAME}` is replaced by an
environment variable (`${NAME:-default}` falls back when it is unset or empty) and `{file:/path/to/secret}` by that file's contents (without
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

`mcp-lazy import CLIENT` does this for a client's user-level stdio servers:

| client | file it reads and rewrites |
|---|---|
| `claude` | `~/.claude.json` (`mcpServers`) |
| `gemini` | `~/.gemini/settings.json` (`mcpServers`) |
| `opencode` | `~/.config/opencode/opencode.json` (`mcp`) |
| `cursor` | `~/.cursor/mcp.json` (`mcpServers`) |
| `vscode` | the user profile's `mcp.json` (`servers`): `~/.config/Code/User/mcp.json` on Linux, `~/Library/Application Support/Code/User/mcp.json` on macOS, `%APPDATA%\Code\User\mcp.json` on Windows |
| `antigravity` | `~/.gemini/config/mcp_config.json` (`mcpServers`; `~/.gemini/antigravity/mcp_config.json` if only that one exists) |
| `windsurf` | `~/.codeium/windsurf/mcp_config.json` (`mcpServers`) |

`--file PATH` picks another file: a project's `.cursor/mcp.json`,
`.vscode/mcp.json` or `.gemini/settings.json`, VS Code Insiders'
`Code - Insiders/User/mcp.json`, and so on. Any other client that keeps its
servers under `mcpServers` with `command`, `args` and `env` (Claude Desktop's
`claude_desktop_config.json`, Cline's `cline_mcp_settings.json`, Kiro's
`~/.kiro/settings/mcp.json`, ...) can be imported with `import cursor --file PATH`.
`--only a,b` and `--except a,b` pick servers (a missing or empty value, or one that
starts with `--`, is a usage error). Remote (http/sse) and disabled
servers are left alone, and so are the client's own per-server settings (Gemini's
`trust` and `timeout`, opencode's `enabled`, `disabledTools`, `autoApprove`, ...).
Gemini's `$VAR`, the editors' `${env:VAR}` and opencode's `{env:VAR}` become `${VAR}`
(opencode's `{file:path}` already means the same; a literal `${` in an opencode entry
is written `$${`, since opencode does not expand it; an opencode entry with `${env:`,
which opencode reads as a `$` before the variable, is skipped and says why). An editor entry that
uses a variable only the editor can fill in (`${input:...}`, `${workspaceFolder}`,
`${userHome}`) or an `envFile` is skipped and says why. A file with comments or
trailing commas is not touched: mcp-lazy would lose them when it rewrites it. A
server that is already in `servers.json` with the same command is just linked, so
two clients can share one entry. If the file already has an `mcp-lazy hub`
entry, a server that hub offers is moved to `servers.json` and its entry is
removed instead of rewritten (`move  NAME: ... (served by hub)`), so its tools
are not listed twice. Key order and everything else in the file stay
as they were; a timestamped backup is kept next to it. If the client's file is a
symbolic link (dotfiles managed with stow or chezmoi), it stays a link: the file it
points to is the one rewritten, and the backup goes next to the link. A link that
leads nowhere is refused. `servers.json`, `settings.json` and the backups are
created readable only by you (`0600`, in a `0700` directory), since they hold the
tokens moved out of the client's file; the client's own file keeps its permissions.
Restart the client's sessions afterwards.

### 3. Optional: import new servers automatically

```bash
mcp-lazy auto-import claude gemini            # turn on, and import now
mcp-lazy auto-import claude --except kitsune  # never move these
mcp-lazy auto-import                          # show the setting
mcp-lazy auto-import off
```

While the daemon runs, it watches those clients' files. When one changes and has
a new stdio server (`claude mcp add ...`, an edit by hand), the server is moved to
`servers.json` and the entry pointed at mcp-lazy within about 15 seconds. The
setting lives in `~/.config/mcp-lazy/settings.json` (next to `servers.json`: with
another `MCP_LAZY_CONFIG`, that file's daemon reads the `settings.json` beside it
and moves servers into that file).

Things to keep in mind:

- It only works while the daemon runs, which is while some session uses
  mcp-lazy (and 10 minutes after). It also runs when the daemon starts, so a
  server added while nothing ran is moved when the next session starts. That
  first session may still start the server directly; the ones after use mcp-lazy.
- Clients rewrite their own files often (Claude Code does on every start). mcp-lazy
  writes only if the file did not change while it worked on it, and retries
  otherwise, so neither side loses the other's change.
- It keeps one rolling backup, `<file>.bak-mcp-lazy-auto`, and logs every server
  it moves in `daemon.log`.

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
<summary><b>Gemini CLI</b> (<code>~/.gemini/settings.json</code>)</summary>

```json
{
  "mcpServers": {
    "filesystem": { "command": "mcp-lazy", "args": ["connect", "filesystem"] }
  }
}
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

<details>
<summary><b>Cursor</b> (<code>~/.cursor/mcp.json</code>), <b>Windsurf</b> (<code>~/.codeium/windsurf/mcp_config.json</code>), <b>Antigravity</b> (<code>~/.gemini/config/mcp_config.json</code>), Claude Desktop, Cline, Kiro</summary>

```json
{
  "mcpServers": {
    "filesystem": { "command": "/home/me/.local/bin/mcp-lazy", "args": ["connect", "filesystem"] }
  }
}
```
</details>

<details>
<summary><b>VS Code</b> (user <code>mcp.json</code>, or <code>.vscode/mcp.json</code>)</summary>

```json
{
  "servers": {
    "filesystem": { "type": "stdio", "command": "/home/me/.local/bin/mcp-lazy", "args": ["connect", "filesystem"] }
  }
}
```

or from a terminal:
`code --add-mcp '{"name":"filesystem","type":"stdio","command":"/home/me/.local/bin/mcp-lazy","args":["connect","filesystem"]}'`
</details>

<details>
<summary><b>Zed</b> (<code>~/.config/zed/settings.json</code>)</summary>

```json
{
  "context_servers": {
    "filesystem": { "command": "/home/me/.local/bin/mcp-lazy", "args": ["connect", "filesystem"] }
  }
}
```
Zed's settings file allows comments, so `import` does not edit it.
</details>

**In editors, give the full path to `mcp-lazy`** (`which mcp-lazy`, or
`%LOCALAPPDATA%\Programs\mcp-lazy\mcp-lazy.exe` on Windows). An editor started
from the dock or the start menu does not read your shell's profile, so
`~/.local/bin` is often not on its `PATH`. `import` writes the full path for you.
For the same reason, `${VAR}` in `servers.json` sees the environment of whichever
client started the daemon; in an editor prefer `{file:...}` for secrets.

| client | `connect` | `hub` |
|---|---|---|
| Claude Code | tested | tested, including a server added mid-session |
| opencode | tested | not tested yet |
| Codex | configuration accepted; session not tested yet | not tested yet |
| Gemini CLI | `import gemini` tested on sample settings; session not tested yet | not tested yet |
| Cursor, VS Code, Antigravity, Windsurf | `import` tested on sample files; session not tested yet | not tested yet |

### Editors (Cursor, VS Code, Antigravity, Windsurf, Zed)

- **`connect` is the better fit.** Editors let you turn single servers on and
  off in their MCP panel, which works per `connect` entry but not inside the hub.
  Cursor also caps server name plus tool name at 60 characters, and the hub's
  `SERVER__` prefix eats into that.
- **The hub only adds servers live if the editor acts on
  `notifications/tools/list_changed`.** Cursor's CLI is reported not to; for the
  others it has not been checked. Without it, a server added to `servers.json`
  shows up after you refresh the hub in the MCP panel or reload the window.
- **Tool limits.** Several editors limit how many tools an agent sees at once
  (and warn above it). With `connect`, each server adds the `mcp_lazy_lifetime`
  tool; set `"lifetime_tool": false` on servers where you would rather keep that
  slot.

## Commands

| command | what it does |
|---|---|
| `mcp-lazy connect NAME` | what your client runs for the `servers.json` entry `NAME` |
| `mcp-lazy run [--idle-timeout SECS] [--] COMMAND [ARGS...]` | the same for a server written right in the client's config, without `servers.json` |
| `mcp-lazy hub [--only a,b] [--except a,b] [--search]` | one client entry for many servers; see [below](#connect-or-hub) |
| `mcp-lazy status [--json]` | the daemon, every open connection, and each server's state, PID, memory and idle time |
| `mcp-lazy keep NAME DURATION` | keeps `NAME` running for at least `DURATION` (`90m`, `2h`, at most `4h`; `off` clears) in every open session |
| `mcp-lazy stop NAME` | stops `NAME` now in every open session that runs it (refused while a call is in progress) |
| `mcp-lazy warmup [--force] [NAME...]` | probes servers now so the first session after an install or update does not wait; `--force` probes even when cached |
| `mcp-lazy import CLIENT [--write]` | moves a client's stdio servers to `connect` entries (`claude`, `gemini`, `opencode`, `cursor`, `vscode`, `antigravity`, `windsurf`) |
| `mcp-lazy auto-import [off \| CLIENT... [--except a,b]]` | keeps doing that for servers added later, while the daemon runs |
| `mcp-lazy daemon` | the shared daemon; started for you by the other commands |

**`run`** passes the client's whole environment and working directory to the
server, the way the client would have started it, so servers that read
`GITHUB_TOKEN` from the client's `env` block or work on "the current project"
keep working. The cache entry depends on the command, its arguments and the
working directory, not on the environment. The command and its arguments are passed
exactly as given: `${...}` and `{file:...}` are not expanded (only `servers.json`
entries are). Updates are noticed as for `connect`,
but there is no `servers.json` entry to change: edit the client's config instead.
(`connect` and `hub` pass the working directory too, for entries without `cwd`,
but not the environment, and their cache entry does not depend on it.)

**`status`** looks like this:

```
mcp-lazy daemon 0.2.0 · pid 48113 · up 2h 05m · 14 connections

KIND     SERVER                         STATE     PID     MEMORY    IDLE    CALLS
connect  gridcraft                      running   51022   9.4 MB    1m 12s  0
run      run-npx-7a58e8d6 (npx -y ...)  running   51190   86.2 MB   12s     1
connect  effectcraft                    sleeping  -       -         -       -
hub      aws-mcp                        failed    -       -         -       -
...

aws-mcp: initialize failed: {"code":-32603,"message":"You must specify a region."}

2 of 14 servers running, 95.6 MB in total.
```

A server is `running`, `sleeping` (not running; the next call starts it),
`starting` (a call is waiting for it to answer `initialize`), or `failed`: it
could not be started and asked for its lists, so the client gets none of its
tools; the last error is shown under the table (`"error"` in `status --json`).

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
claude mcp add --scope user hub -- mcp-lazy hub --search        # three tools that reach all the others
```

(Codex: `command = "mcp-lazy"`, `args = ["hub"]`; opencode: `["mcp-lazy", "hub"]`;
Cursor, Windsurf, Antigravity: `"hub": {"command": "/full/path/mcp-lazy", "args": ["hub"]}`
under `mcpServers`; VS Code: the same under `servers`, with `"type": "stdio"`.)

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
  The running servers are asked all at once; one busy with a long call holds up
  only that list, for at most 30 seconds, after which its cached part is used.
  Other requests keep being answered meanwhile.
- Requests a server sends to the client (sampling, roots, elicitation) get a hub
  id, so two servers cannot clash, and the answer goes back to the right server.
- **`--search` offers three tools instead of all of them**, for clients that expose
  only part of a long tool list, or to keep the list out of the agent's context.
  `list_tools` (optionally for one `server`) gives every tool's name by server in
  a few lines (servers with the same tools share a line; past 16 000 characters
  only the counts), and names the servers whose tools are not known yet, with
  the reason, so the agent does not take them for absent. `search_tools` with a `query` returns the best matches short:
  name, first line of the description and the server's hints (`readOnlyHint`,
  `destructiveHint`, ...), which the client cannot show since every call reaches
  it as `call_tool`; with `names` it returns those tools in full, with their input
  schemas, as many as fit in 8 KB (it names the rest, to ask for next). Results
  stay small because some clients (Antigravity) cut long tool results. `call_tool` takes a tool's full `name` and its `arguments` and calls it,
  as if the client had called it directly. The instructions explain all three.
  Searching reads the cached lists and starts no server; prompts and resources
  are offered as usual. `initialize` waits at most 2 seconds for servers that are
  not cached yet (after an update they are all probed again), because some
  clients give up after 5; a search waits for them. When the servers' tools
  change, `notifications/tools/list_changed` tells the client to read the list
  again.

## Server lifetime

The idle timer cannot know that an editor holds an unsaved document, or that you
are done with a heavy server. Two ways to tell it:

**The agent**, through a tool. Each server's tool list gains `mcp_lazy_lifetime`,
answered by mcp-lazy itself:

| action | effect |
|---|---|
| `extend` with `minutes` (1–240) | keeps the server running at least that long, even when idle |
| `stop` | stops it now and frees its memory; unsaved state is lost, and the next call starts it again |
| `status` | whether it runs, and when it would stop |

The server's `instructions` get a short paragraph about the tool, so the agent
knows it is there and why. In a test with a spreadsheet server, Claude was told
"I'll be back in 45 minutes, don't lose this" and called `extend` for 60 minutes
on its own. With the hub there is one such tool with a `server` parameter,
listing only the servers that enable it.

Turning `lifetime_tool` on or off in servers.json reaches open sessions within
`MCP_LAZY_UPDATE_CHECK` seconds: the tool appears or goes away, announced with
`notifications/tools/list_changed`, and with the hub its `server` list follows.
The paragraph in `instructions` does not follow: a client reads them once, at
`initialize`, so it changes in the next session. (With the hub, a server that
is running keeps its old settings until it stops, as for any other change.)

It is on by default, so the agent can free a server as soon as it is done with
it instead of leaving it up until the idle timer runs out. Each server then
carries one more tool and a sentence in its instructions; set
`"lifetime_tool": false` on a server to leave them out. For a server whose state
must never be dropped, `idle_timeout: 0` is simpler than counting on the agent.

**You**, from a terminal: `mcp-lazy keep NAME 2h` and `mcp-lazy stop NAME` act on
that server in every open session, whether or not it has the tool, and
`mcp-lazy status` shows the remaining extension.

## Shared servers

Many MCP servers are thin wrappers around a web API: they keep nothing between
calls, so one process could serve every session. Mark such a server with
`"shared": true` in servers.json and every session that uses it, through
`connect` or the hub, talks to the same process:

```json
{
  "weather": { "command": "npx", "args": ["-y", "some-weather-mcp"], "shared": true }
}
```

With five sessions open, that is one process instead of five.

- **Only for servers without per-session state.** A shared server sees every
  session's calls. Do not share a browser, an editor, a server that works on
  files under the client's roots, or one that holds a login, a transaction or
  open documents: one session would see or change another's. `import` never
  sets `shared`; you choose.
- **Ids stay private.** mcp-lazy rewrites each session's request ids (and
  progress tokens and cancellations) on the way in and restores them on the way
  out, so every session gets only its own answers and progress.
- **Questions from the server** (`sampling/createMessage`, `roots/list`,
  `elicitation/create`) go to a session that supports them: the one with the most
  recent call in progress, which is almost always the call that caused the
  question, else the one that called last. The server is started with the client
  capabilities of every attached session. Since the routing is a best guess when
  several sessions call at once, a server that relies on the client's roots is
  better left unshared.
- **Notifications:** `notifications/resources/updated` goes to the sessions
  subscribed to that resource (the server hears the first `subscribe` and the
  last `unsubscribe`, and a process started again after a stop is subscribed
  to what the sessions still hold); list changes and log messages go to every
  session.
- **Lifetime:** the process starts on the first call of any session and stops
  after `idle_timeout` without calls from any of them, or right away when the
  last session using it closes. `mcp_lazy_lifetime stop` and `mcp-lazy stop` are
  refused while other sessions use it; `extend` keeps it up for all.
- **Working directory:** a shared server cannot follow one session's project,
  so without `cwd` it starts in your home directory. Set `cwd` if it reads or
  writes files relative to where it runs.
- **One process at a time per server**: a stdio server usually handles one
  request after another, so a slow call from one session makes the others wait.
- **A session that stops reading** (a suspended or hung client) does not hold
  up the others: what the server sends it waits in memory, and once more than
  32 MiB wait (`MCP_LAZY_SHARED_QUEUE_MB`) that session is disconnected.
- Sessions share a process only when the server's settings and the MCP protocol
  version their client asked for are the same. After a change to servers.json,
  each session moves to a new process once it has no call in progress; the old
  one stops when its last session has moved. `mcp-lazy run` is never shared.
- `mcp-lazy status` lists a shared server under each session that uses it,
  marked `shared ×N`, and counts its memory once.

## Things to know

- **Stopping loses in-memory state.** When a server is stopped after
  `idle_timeout`, whatever it held in memory (an unsaved document, a login made
  inside the session) is gone; the next call starts a fresh process with the same
  `initialize`. Raise `idle_timeout`, or set it to `0`, for servers where that matters.
- **A running server is never interrupted** by an update or by the idle timer
  while a call is in flight. A new version starts the next time it is needed.
- **Closing a session stops its servers, and what they started.** When the
  client exits (cleanly or not), each of its real servers gets its stdin closed
  and 3 seconds to leave; then whatever is left of it gets SIGTERM, and 2 seconds
  later is killed. "Whatever is left" includes the processes a launcher such as
  `npx` or `uvx` started: on Linux and macOS the server's process group, on
  Windows a job object. The idle timer stops a server the same way.
- **A server that never answers is given up on.** A real server gets 90 seconds
  (`MCP_LAZY_START_TIMEOUT`) to answer `initialize`. After that it is killed,
  with what it started, and the calls that waited for it fail with an error that
  says so and shows its last stderr lines; the next call starts it again.
  Meanwhile the session still answers `ping` and the cached lists, and a client
  that leaves ends the start at once.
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
  `$XDG_RUNTIME_DIR`, or, when that is not set, in `mcp-lazy-$USER` in the temp
  dir, which the daemon creates with mode `0700`. Before using that directory,
  the daemon and every command that talks to it (`connect`, `run`, `hub`,
  `status`, `keep`, `stop`, and `update` when it hands over) check that it is a
  real directory (not a symlink), owned by you and not writable by anyone else,
  and that the socket is yours; otherwise they stop with an error and send
  nothing. That stops another user who created `/tmp/mcp-lazy-$USER` first from
  putting their own socket in its place. Remove such a directory, or set
  `XDG_RUNTIME_DIR` to one of your own.
- **Files:** the cache directory (`~/.cache/mcp-lazy`) is made `0700`, and the
  cache files and `daemon.log`, which hold tool lists and the servers' stderr,
  `0600`, including those left by older versions.
- **Windows:** the daemon listens on `127.0.0.1` on a port the system picks and
  writes `PORT TOKEN` to `%LOCALAPPDATA%\mcp-lazy\run\mcp-lazy.endpoint`
  (`mcp-lazy-HASH.endpoint` for another `servers.json`), a folder only you (and
  administrators) can read. Every connection must send that
  random 256-bit token first, or it is dropped. Other users of the machine can
  see the port but cannot use it.
- **Updates** trust the release key built into the binary, not the download
  channel; see [Update](#update).

## Troubleshooting

**Where is the log?** `~/.cache/mcp-lazy/daemon.log` (on Windows
`%LOCALAPPDATA%\mcp-lazy\daemon.log`) has the daemon's messages
and server stderr unless `capture_stderr` is disabled (a line over 4 KiB is cut).
The setting applies to new server processes. It leaves existing logs and MCP messages unchanged.
When the log is over 5 MB,
at daemon start or while the daemon runs, it is moved to `daemon.log.1`. A write
error on the log (a full disk) is ignored, never fatal. The daemons of different
`servers.json` files share it; each one's `listening on ... (servers: FILE)` line
says which file it serves.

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

An old daemon does not know `hub` and closes such connections. One from 0.5.0 or
earlier runs servers without `cwd` in the directory it was started from,
whichever session uses them.

**The connection takes 15 seconds and then fails.** On Linux and macOS, the socket
path (`$XDG_RUNTIME_DIR/mcp-lazy.sock`, or `mcp-lazy-HASH.sock` with another
`servers.json`) must be shorter than 108 bytes (104 on macOS). Point `XDG_RUNTIME_DIR` at a shorter directory. On Windows, check that
nothing blocks connections to `127.0.0.1`.

**The tool list is out of date.** See the note on package runners under
[Define the servers](#1-define-the-servers). Deleting `~/.cache/mcp-lazy/*.json`
forces a fresh probe the next time each server is listed.

## Going back

`mcp-lazy import CLIENT --write` saves the previous file next to it as
`<file>.bak-mcp-lazy-<date>` (auto-import keeps `<file>.bak-mcp-lazy-auto`). To
undo it, turn auto-import off, close the client, copy the backup over its file,
and stop the daemon:

```bash
pkill -f 'mcp-lazy daemon'
rm -rf ~/.config/mcp-lazy ~/.cache/mcp-lazy   # optional: remove its files
```

On Windows: `Get-Process mcp-lazy | Stop-Process`, then optionally remove
`%APPDATA%\mcp-lazy` and `%LOCALAPPDATA%\mcp-lazy`.

## Environment

| variable | default | |
|---|---|---|
| `MCP_LAZY_CONFIG` | `$XDG_CONFIG_HOME/mcp-lazy/servers.json` | server definitions; a file other than the default (also through `XDG_CONFIG_HOME`) gets a daemon of its own, so clients with different files never mix |
| `MCP_LAZY_DAEMON_IDLE` | `600` | seconds the daemon stays up with no connections |
| `MCP_LAZY_UPDATE_CHECK` | `30` | seconds between checks for updated servers, per session |
| `MCP_LAZY_START_TIMEOUT` | `90` | seconds a real server gets to answer `initialize` before it is killed and the calls waiting for it fail |
| `MCP_LAZY_AUTO_IMPORT_CHECK` | `15` | seconds between checks of the clients' files for auto-import |
| `MCP_LAZY_SHARED_QUEUE_MB` | `32` | MiB a [shared server](#shared-servers) may have waiting for one session before that session is disconnected as not reading |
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
servers, `status`, `warmup`, the lifetime tool, `keep`/`stop`, importing from
Gemini CLI, opencode, Cursor and VS Code, and auto-import; and, for the hub, routing by prefix, each server
starting on its own first call, prompt and resource prefixes, `--only`/`--except`,
and servers added and removed while a session is open;
servers starting in their session's directory, one daemon per `servers.json`,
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
