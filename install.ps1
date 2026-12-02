# Install mcp-lazy on Windows (PowerShell 5.1 or 7):
#
#   irm https://raw.githubusercontent.com/oxakromax/mcp-lazy/main/install.ps1 | iex
#
# MCP_LAZY_VERSION         a tag such as v0.2.0 (default: the latest release)
# MCP_LAZY_INSTALL_DIR     default: %LOCALAPPDATA%\Programs\mcp-lazy
# MCP_LAZY_NO_MODIFY_PATH  set to leave your user PATH alone
#
# Checks the SHA-256 from the release's SHA256SUMS. Later updates: `mcp-lazy update`.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$repo = 'oxakromax/mcp-lazy'
$asset = 'mcp-lazy-windows-x86_64.exe'   # also runs on ARM64 Windows, emulated
if ($env:MCP_LAZY_VERSION) { $base = "https://github.com/$repo/releases/download/$($env:MCP_LAZY_VERSION)" } else { $base = "https://github.com/$repo/releases/latest/download" }
if ($env:MCP_LAZY_INSTALL_DIR) { $dir = $env:MCP_LAZY_INSTALL_DIR } else { $dir = Join-Path $env:LOCALAPPDATA 'Programs\mcp-lazy' }

[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("mcp-lazy-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    Write-Host "downloading $asset from $base"
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile (Join-Path $tmp $asset)
    Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile (Join-Path $tmp 'SHA256SUMS')
    $expected = $null
    foreach ($line in Get-Content (Join-Path $tmp 'SHA256SUMS')) {
        $parts = $line -split '\s+', 2
        if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $asset) { $expected = $parts[0].ToLower() }
    }
    $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $tmp $asset)).Hash.ToLower()
    if (-not $expected -or $expected -ne $actual) { throw "checksum mismatch for $asset (expected '$expected', got '$actual')" }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $exe = Join-Path $dir 'mcp-lazy.exe'
    if (Test-Path $exe) {
        # A running mcp-lazy.exe cannot be overwritten, but it can be moved aside.
        $old = "$exe.old"
        if (Test-Path $old) { Remove-Item -Force $old -ErrorAction SilentlyContinue }
        if (Test-Path $old) { $old = "$exe.old$([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())" }
        Move-Item -Force $exe $old
    }
    Move-Item -Force (Join-Path $tmp $asset) $exe
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

Write-Host "installed $(& $exe --version) at $exe"
if (-not $env:MCP_LAZY_NO_MODIFY_PATH) {
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not (($userPath -split ';') -contains $dir)) {
        if ($userPath) { $newPath = "$userPath;$dir" } else { $newPath = $dir }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Host "added $dir to your user PATH; open a new terminal to use it"
    }
}
