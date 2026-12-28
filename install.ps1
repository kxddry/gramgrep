# .\install.ps1 [-NoSetup | -Uninstall]  (TDOTME_VERSION=X.Y.Z pins a release)
[CmdletBinding(DefaultParameterSetName='Install')]
param(
    [Parameter(ParameterSetName='Install')][switch]$NoSetup,
    [Parameter(ParameterSetName='Remove')][switch]$Uninstall
)

$ErrorActionPreference = 'Stop'
$dir = $env:TDOTME_BIN_DIR
if (!$dir) { $dir = Join-Path $env:LOCALAPPDATA 'Programs\tdotme' }
if ($dir -notmatch '^[A-Za-z]:[\\/]') { throw 'Use an absolute local installation directory' }
$dest = Join-Path $dir 'tdotme.exe'
$receipt = Join-Path $dir '.tdotme.sha256'

function Test-TdotmeInstallation {
    $current = Get-Item -LiteralPath $dest -Force -ErrorAction SilentlyContinue
    $record = Get-Item -LiteralPath $receipt -Force -ErrorAction SilentlyContinue
    if (!$current -and !$record) { return $false }
    $unsafe = [IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint
    if (!$current -or !$record -or ($current.Attributes -band $unsafe) -or
        ($record.Attributes -band $unsafe) -or $record.Length -ne 64 -or
        (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash -ne [IO.File]::ReadAllText($receipt)) {
        throw "Unmanaged or changed installation, leaving $dest and $receipt untouched"
    }
    return $true
}
$existing = Test-TdotmeInstallation
if ($Uninstall) {
    if ($existing) { Remove-Item -LiteralPath $dest, $receipt }
    return
}

$arch = $env:PROCESSOR_ARCHITEW6432
if (!$arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
if ($arch -ne 'AMD64') { throw 'tdotme requires x64 Windows' }
$asset = 'tdotme-x86_64-pc-windows-msvc.exe'
$releases = 'https://github.com/kxddry/tdotme/releases'
$base = "$releases/latest/download"
if ($env:TDOTME_VERSION) {
    if ($env:TDOTME_VERSION -cnotmatch '^[0-9]+\.[0-9]+\.[0-9]+$') { throw 'Expected X.Y.Z' }
    $base = "$releases/download/tdotme-v$env:TDOTME_VERSION"
}

[void][IO.Directory]::CreateDirectory($dir)
$tmp = Join-Path $dir ([IO.Path]::GetRandomFileName())
$tmpReceipt = Join-Path $dir ([IO.Path]::GetRandomFileName())
try {
    Invoke-WebRequest -Uri "$base/SHA256SUMS" -OutFile $tmp -UseBasicParsing
    $pattern = '^([0-9a-f]{64})  ' + [regex]::Escape($asset) + '$'
    $lines = @(Get-Content -LiteralPath $tmp | Where-Object { $_ -cmatch $pattern })
    if ($lines.Count -ne 1) { throw "Invalid checksum entry for $asset" }
    $expected = $lines[0].Substring(0, 64)
    Invoke-WebRequest -Uri "$base/$asset" -OutFile $tmp -UseBasicParsing
    if ((Get-Item -LiteralPath $tmp).Length -eq 0) { throw 'Empty release binary' }
    if ((Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash -ne $expected) { throw 'Checksum mismatch' }
    [IO.File]::WriteAllText($tmpReceipt, $expected, [Text.Encoding]::ASCII)
    if (Test-TdotmeInstallation) {
        [IO.File]::Replace($tmp, $dest, [NullString]::Value)
        [IO.File]::Replace($tmpReceipt, $receipt, [NullString]::Value)
    } else {
        [IO.File]::Move($tmp, $dest)
        [IO.File]::Move($tmpReceipt, $receipt)
    }
} finally {
    if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp }
    if (Test-Path -LiteralPath $tmpReceipt) { Remove-Item -LiteralPath $tmpReceipt }
}
Write-Host "Installed $dest"
if (($env:Path -split ';') -notcontains $dir) {
    Write-Host "Add $dir to your user PATH to run tdotme by name."
}
if (!$existing -and !$NoSetup -and [Environment]::UserInteractive -and
    ![Console]::IsInputRedirected -and ![Console]::IsOutputRedirected -and ![Console]::IsErrorRedirected) {
    & $dest setup
    if ($LASTEXITCODE -ne 0) { throw 'Installed tdotme, but setup did not finish.' }
} else {
    $escapedDest = $dest.Replace("'", "''")
    Write-Host "To configure a client, run & '$escapedDest' setup"
}
