param(
    [string]$ExecutableDirectory = (Join-Path $PSScriptRoot '..\target\release-fast'),
    [string]$RuntimeDirectory = (Join-Path $env:LOCALAPPDATA 'ZedChdck-runtime')
)

$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Path $RuntimeDirectory -Force | Out-Null
New-Item -ItemType Directory -Path $ExecutableDirectory -Force | Out-Null
$archive = Join-Path $RuntimeDirectory 'pdfium-win-x64-8193.tgz'
$expectedHash = '7AF887B8D1644395B5B2F536C67E58C8901E6CD5D3AE78B6D1AA94E6CB92017F'
if (!(Test-Path -LiteralPath $archive)) {
    Invoke-WebRequest 'https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8193/pdfium-win-x64.tgz' -OutFile $archive
}
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $expectedHash) {
    throw 'Pdfium archive checksum does not match the pinned release.'
}
& tar -xf $archive -C $RuntimeDirectory
if ($LASTEXITCODE -ne 0) { throw 'Could not extract Pdfium.' }
Copy-Item -LiteralPath (Join-Path $RuntimeDirectory 'bin\pdfium.dll') -Destination $ExecutableDirectory -Force
Copy-Item -LiteralPath (Join-Path $RuntimeDirectory 'LICENSE') -Destination (Join-Path $ExecutableDirectory 'PDFIUM-LICENSE') -Force
$licenses = Join-Path $RuntimeDirectory 'licenses'
if (Test-Path -LiteralPath $licenses) {
    $licenseDestination = Join-Path $ExecutableDirectory 'pdfium-licenses'
    New-Item -ItemType Directory -Path $licenseDestination -Force | Out-Null
    Get-ChildItem -LiteralPath $licenses | Copy-Item -Destination $licenseDestination -Recurse -Force
}
Write-Output "Pdfium installed in $ExecutableDirectory. DOCX/DOC/PPTX/PDF-layout conversion also requires LibreOffice."
