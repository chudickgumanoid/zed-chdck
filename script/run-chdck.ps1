param(
    [string]$Executable = '',
    [string]$ProfileDirectory = (Join-Path $env:LOCALAPPDATA 'ZedChdck'),
    [string[]]$Paths = @()
)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Executable)) {
    $candidates = @(
        (Join-Path $PSScriptRoot '..\target\release-fast\zed.exe'),
        (Join-Path $PSScriptRoot '..\target\release\zed.exe'),
        (Join-Path $PSScriptRoot '..\target\debug\zed.exe')
    )
    $Executable = $candidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    if (!$Executable) {
        throw 'No built zed.exe found. Build first with: cargo build --profile release-fast -p zed'
    }
}
$Executable = (Resolve-Path -LiteralPath $Executable).Path
$ExecutableDir = Split-Path -Parent $Executable
$ProfileDirectory = [IO.Path]::GetFullPath($ProfileDirectory)
$originalConfig = Join-Path $env:APPDATA 'Zed'
$originalData = Join-Path $env:LOCALAPPDATA 'Zed'
if ($ProfileDirectory -eq $originalData -or $ProfileDirectory -eq $originalConfig) {
    throw 'Choose a separate directory for the fork profile.'
}

$migrationMarker = Join-Path $ProfileDirectory 'profile-import.json'
if (!(Test-Path -LiteralPath $migrationMarker)) {
    if (Test-Path -LiteralPath $ProfileDirectory) {
        throw 'The profile directory already exists without an import marker. Choose a new directory to avoid overwriting it.'
    }
    New-Item -ItemType Directory -Path $ProfileDirectory | Out-Null
    if (Test-Path -LiteralPath $originalConfig) {
        Copy-Item -LiteralPath $originalConfig -Destination (Join-Path $ProfileDirectory 'config') -Recurse
    }
    $extensions = Join-Path $originalData 'extensions'
    if (Test-Path -LiteralPath $extensions) {
        Copy-Item -LiteralPath $extensions -Destination (Join-Path $ProfileDirectory 'extensions') -Recurse
    }
    @{ importedAt = [DateTimeOffset]::Now.ToString('o'); config = $originalConfig; extensions = $extensions } |
        ConvertTo-Json | Set-Content -LiteralPath $migrationMarker -Encoding UTF8
}

if (!(Test-Path -LiteralPath (Join-Path $ExecutableDir 'pdfium.dll'))) {
    & (Join-Path $PSScriptRoot 'setup-chdck-preview.ps1') -ExecutableDirectory $ExecutableDir
}

$previousUpdateExplanation = $env:ZED_UPDATE_EXPLANATION
$previousRemoteBuild = $env:ZED_BUILD_REMOTE_SERVER
$previousReleaseChannel = $env:ZED_RELEASE_CHANNEL
try {
    $env:ZED_UPDATE_EXPLANATION = 'This is the chdck source build. Update it from the fork to retain document previews.'
    $env:ZED_BUILD_REMOTE_SERVER = 'never'
    $env:ZED_RELEASE_CHANNEL = 'nightly'
    & $Executable '--user-data-dir' $ProfileDirectory @Paths
} finally {
    $env:ZED_UPDATE_EXPLANATION = $previousUpdateExplanation
    $env:ZED_BUILD_REMOTE_SERVER = $previousRemoteBuild
    $env:ZED_RELEASE_CHANNEL = $previousReleaseChannel
}
