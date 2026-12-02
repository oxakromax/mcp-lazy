#!/bin/sh
# Install mcp-lazy on Linux or macOS:
#
#   curl -fsSL https://raw.githubusercontent.com/oxakromax/mcp-lazy/main/install.sh | sh
#
# MCP_LAZY_VERSION      a tag such as v0.2.0 (default: the latest release)
# MCP_LAZY_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#
# Checks the SHA-256 from the release's SHA256SUMS, and its minisign signature
# too when `minisign` is installed. Later updates: `mcp-lazy update`.
set -eu

repo=oxakromax/mcp-lazy
pubkey=RWT4xE9CdQHZsSZPKI+K+OOUYMISw1r8ljsBiDv/oo7PlE6Nd55HVBo3

case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) echo "mcp-lazy: unsupported system $(uname -s); on Windows use install.ps1" >&2; exit 1 ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) echo "mcp-lazy: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
asset="mcp-lazy-$os-$arch"
if [ -n "${MCP_LAZY_VERSION:-}" ]; then
    base="https://github.com/$repo/releases/download/$MCP_LAZY_VERSION"
else
    base="https://github.com/$repo/releases/latest/download"
fi
dir="${MCP_LAZY_INSTALL_DIR:-$HOME/.local/bin}"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM
fetch() { curl -fsSL --proto '=https' --proto-redir '=https' -o "$tmp/$1" "$base/$1"; }

echo "downloading $asset from $base"
fetch "$asset"
fetch SHA256SUMS
expected=$(awk -v a="$asset" '{ f = $2; sub(/^\*/, "", f) } f == a { print $1 }' "$tmp/SHA256SUMS")
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$tmp/$asset" | awk '{ print $1 }')
else
    actual=$(shasum -a 256 "$tmp/$asset" | awk '{ print $1 }')
fi
if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
    echo "mcp-lazy: checksum mismatch for $asset (expected '$expected', got '$actual')" >&2
    exit 1
fi
if command -v minisign >/dev/null 2>&1; then
    fetch SHA256SUMS.minisig
    minisign -Vqm "$tmp/SHA256SUMS" -P "$pubkey"
    echo "signature verified"
fi

mkdir -p "$dir"
chmod 755 "$tmp/$asset"
mv -f "$tmp/$asset" "$dir/mcp-lazy"
echo "installed $("$dir/mcp-lazy" --version) at $dir/mcp-lazy"
case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "note: $dir is not on your PATH; add it, or call mcp-lazy by its full path" ;;
esac
