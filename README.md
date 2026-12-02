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
MCP client ──stdio──▶ mcp-lazy connect NAME ──local socket──▶ mcp-lazy daemon ──stdio──▶ real server
(Claude Code,         (one per server entry,                 (one per user,            (one per session,
 Codex, opencode)      ~2.7 MB, std-only Rust)                shared by all clients)     only while used)
```

- `mcp-lazy connect NAME` is what the client runs. It forwards stdin/stdout to
  the daemon, starting the daemon if needed. On Linux and macOS that is a Unix
  socket (`$XDG_RUNTIME_DIR/mcp-lazy.sock`); on Windows, a loopback TCP port
  guarded by a per-user token (see [Security](#security)).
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

`servers.json` lives in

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
| `idle_timeout` | seconds without traffic before the real server is stopped; default 1800, `0` = keep it until the session ends |

Server names may use letters, digits, `-`, `_` and `.`.

On Windows, `command` is looked up like the shell does, so `"command": "npx"`
finds `npx.cmd`; `"cmd", ["/c", "npx", ...]` works as well. Use `\\` or `/` in
JSON paths.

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
- Log: `~/.cache/mcp-lazy/daemon.log` (`%LOCALAPPDATA%\mcp-lazy\daemon.log` on
  Windows): the daemon and the servers' stderr. When the daemon starts and the
  log is over 5 MB, it is moved to `daemon.log.1`.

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
(`src/bin/fake_server.rs`) and cover lazy start, the shared cache, idle stop
and restart, long calls outliving the idle timer, update notifications, both
transports, the daemon hand-over, and `mcp-lazy update` against a local fake
release signed with a test key (good, forged and replayed signatures).
CI runs `cargo fmt --check`, `cargo clippy` and the tests on Linux, macOS and
Windows, plus a build with the minimum Rust version.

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
