[CmdletBinding()]
param(
    [ValidateSet('Usb', 'Replay', 'Simulator')]
    [string] $Mode = 'Usb',
    [string] $Port,
    [ValidateSet('subway', 'hand-tracking')]
    [string] $Recording = 'subway'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$settingsDir = Join-Path $env:LOCALAPPDATA 'AirGlove/stand'
$settingsFile = Join-Path $settingsDir 'profiles.json'
New-Item -ItemType Directory -Force -Path $settingsDir | Out-Null
if (-not (Test-Path -LiteralPath $settingsFile)) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'profiles.json') -Destination $settingsFile
}

$launchArgs = @()
if ($Mode -eq 'Usb') {
    $launchArgs += '--usb'
    if ($Port) { $launchArgs += @('--port', $Port) }
}
if ($Mode -eq 'Replay') {
    $replay = Join-Path $PSScriptRoot "recordings/$Recording.aglog"
    $launchArgs = @('--replay', $replay)
}
if ($Mode -eq 'Simulator') {
    $launchArgs = @('--simulator')
}

$previousSettings = $env:AIRGLOVE_PROFILES_FILE
$env:AIRGLOVE_PROFILES_FILE = $settingsFile
try {
    $exe = Join-Path $root 'AirGlove.exe'
    if (Test-Path -LiteralPath $exe) {
        & $exe @launchArgs
        return
    }

    $cargo = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if (-not $cargo) { throw 'AirGlove.exe is missing. Use the portable stand ZIP or install Rust to build from source.' }
    Push-Location $root
    try {
        & $cargo.Source run --release --locked -- @launchArgs
        if ($LASTEXITCODE -ne 0) { throw 'AirGlove could not be built or started.' }
    } finally {
        Pop-Location
    }
} finally {
    $env:AIRGLOVE_PROFILES_FILE = $previousSettings
}
