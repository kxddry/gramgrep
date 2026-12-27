# .\install.ps1 [-Uninstall]  (GRAMFORGE_VERSION=X.Y.Z pins a release)
[CmdletBinding()]
param([switch]$Uninstall)

$ErrorActionPreference = 'Stop'
$dir = $env:GRAMFORGE_BIN_DIR
if (!$dir) { $dir = Join-Path $env:LOCALAPPDATA 'Programs\Gramforge' }
if ($dir -notmatch '^[A-Za-z]:[\\/]') { throw 'Use an absolute local installation directory' }
$dest = Join-Path $dir 'gramforge.exe'
$existing = Get-Item -LiteralPath $dest -Force -ErrorAction SilentlyContinue
if ($existing -and ($existing.PSIsContainer -or ($existing.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
    throw "Unsafe installation path: $dest"
}
if ($Uninstall) {
    if ($existing) { Remove-Item -LiteralPath $dest }
    return
}

$arch = $env:PROCESSOR_ARCHITEW6432
if (!$arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
if ($arch -ne 'AMD64') { throw 'Gramforge requires x64 Windows' }
$asset = 'gramforge-x86_64-pc-windows-msvc.exe'
$releases = 'https://github.com/kxddry/tg-mcp/releases'
$base = "$releases/latest/download"
if ($env:GRAMFORGE_VERSION) {
    if ($env:GRAMFORGE_VERSION -cnotmatch '^[0-9]+\.[0-9]+\.[0-9]+$') { throw 'Expected X.Y.Z' }
    $base = "$releases/download/gramforge-v$env:GRAMFORGE_VERSION"
}

[void][IO.Directory]::CreateDirectory($dir)
$tmp = Join-Path $dir ([IO.Path]::GetRandomFileName())
try {
    Invoke-WebRequest -Uri "$base/SHA256SUMS" -OutFile $tmp -UseBasicParsing
    $pattern = '^([0-9a-f]{64})  ' + [regex]::Escape($asset) + '$'
    $lines = @(Get-Content -LiteralPath $tmp | Where-Object { $_ -cmatch $pattern })
    if ($lines.Count -ne 1) { throw "Invalid checksum entry for $asset" }
    $expected = $lines[0].Substring(0, 64)
    Invoke-WebRequest -Uri "$base/$asset" -OutFile $tmp -UseBasicParsing
    if ((Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash -ne $expected) { throw 'Checksum mismatch' }
    if ($existing) {
        [IO.File]::Replace($tmp, $dest, [NullString]::Value)
    } else {
        [IO.File]::Move($tmp, $dest)
    }
} finally {
    if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp }
}
Write-Host "Installed $dest"
Write-Host "Run & '$dest' setup"
