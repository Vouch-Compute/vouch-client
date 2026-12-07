# Builds the unsigned Windows test installer (NSIS) on a local Windows PC, the same way the `bundle windows-x86_64`
# job in .github/workflows/client.yml does, without spending CI minutes:
#   * default tauri.conf.json (+ tauri.windows.conf.json): identifier com.vouchcompute.app.dev, dev update channel
#     (http://127.0.0.1:3000/updates/vouchcompute-dev/...), dev updater public key;
#   * POOL_RELEASE is not set, so scripts/sidecars.mjs builds pool-core and pool-runner (--features onnx) in the
#     release profile with dev trust, as the workflow's test bundle does;
#   * a throwaway updater key signs the updater artifacts (.sig), as in CI. It lives in a temp dir and is deleted.
# Nothing is code-signed. The script never runs or installs what it builds.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File client\pool-app\scripts\build-windows-test.ps1 `
#     [-Out C:\path\to\copy.exe] [-SkipNpmCi]
param(
  [string]$Out = "",
  [switch]$SkipNpmCi
)
$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

function Invoke-Step([string]$Name, [scriptblock]$Body) {
  Write-Host "== $Name"
  & $Body
  if ($LASTEXITCODE -ne 0) { throw "$Name failed (exit $LASTEXITCODE)" }
}

$app = Split-Path -Parent $PSScriptRoot
$client = Split-Path -Parent $app
$started = Get-Date

foreach ($tool in "cargo", "rustc", "node", "npm") {
  if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "$tool is not on PATH" }
}
$busy = Get-Process cargo, rustc -ErrorAction SilentlyContinue
if ($busy) { throw "another cargo/rustc build is running (pids $($busy.Id -join ', ')); wait for it to finish" }

# Match the workflow: no release-signing configuration, no prod features.
Remove-Item Env:POOL_RELEASE, Env:POOL_RELEASE_FEATURES -ErrorAction SilentlyContinue

Push-Location $client
try {
  Invoke-Step "Runtime pack (pinned source, SHA-256 checked)" { node pool-app/scripts/runtime-packs.mjs }
} finally { Pop-Location }

Push-Location $app
$keyDir = Join-Path ([IO.Path]::GetTempPath()) ("vouch-updater-" + [guid]::NewGuid().ToString("N"))
try {
  if (-not $SkipNpmCi) { Invoke-Step "Tauri CLI (npm ci)" { npm ci --no-audit --no-fund } }

  New-Item -ItemType Directory -Path $keyDir | Out-Null
  $keyFile = Join-Path $keyDir "updater.key"
  Invoke-Step "Ephemeral updater key" { npx tauri signer generate --ci -w $keyFile -f | Out-Null }
  if (-not (Test-Path $keyFile) -or (Get-Item $keyFile).Length -eq 0) { throw "no updater key generated" }

  $env:TAURI_SIGNING_PRIVATE_KEY = ((Get-Content -Raw $keyFile) -replace "`r", "").Trim()
  $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ""
  # beforeBuildCommand runs scripts/sidecars.mjs --release: builds the sidecars and copies them to src-tauri/binaries.
  Invoke-Step "Bundle (nsis)" { npx tauri build --bundles nsis }
} finally {
  Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY, Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
  Remove-Item -Recurse -Force $keyDir -ErrorAction SilentlyContinue
  Pop-Location
}

$targetDir = (cargo metadata --format-version 1 --no-deps --manifest-path (Join-Path $client "Cargo.toml") | ConvertFrom-Json).target_directory
$exe = Get-ChildItem (Join-Path $targetDir "release\bundle\nsis\*.exe") | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $exe) { throw "no NSIS installer found under $targetDir\release\bundle\nsis" }
$final = $exe.FullName
if ($Out) {
  Copy-Item -Force $exe.FullName $Out
  $final = (Resolve-Path $Out).Path
}
$hash = (Get-FileHash -Algorithm SHA256 $final).Hash.ToLower()
$elapsed = (Get-Date) - $started
Write-Host ""
Write-Host "installer: $final"
Write-Host "size:      $((Get-Item $final).Length) bytes"
Write-Host "sha256:    $hash"
Write-Host ("time:      {0:hh\:mm\:ss}" -f $elapsed)
