# Builds, signs and publishes a new release that installed copies will pick up.
param([Parameter(Mandatory)][string]$Notes, [switch]$SkipBuild)
# Native tools write progress to stderr; check exit codes instead of stopping on stderr.
$ErrorActionPreference = "Continue"
$conf = Get-Content "src-tauri/tauri.conf.json" -Raw | ConvertFrom-Json
$v = $conf.version
$env:TAURI_SIGNING_PRIVATE_KEY = "$env:USERPROFILE\.super-prompt\updater.key"
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ""
if (-not $SkipBuild) {
  cmd /c "npx tauri build 2>&1"
  if ($LASTEXITCODE) { throw "Build failed" }
}
# Run inside src-tauri so its .cargo/config.toml (short build folder) applies.
Push-Location src-tauri
$target = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).target_directory
Pop-Location
$dir = Join-Path $target "release/bundle/nsis"
$asset = "Super-Prompt_${v}_x64-setup.exe"
$out = Join-Path $env:TEMP "super-prompt-release-$v"
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item (Join-Path $dir "Super Prompt_${v}_x64-setup.exe") (Join-Path $out $asset) -Force -ErrorAction Stop
$sig = Get-Content (Join-Path $dir "Super Prompt_${v}_x64-setup.exe.sig") -Raw
$repo = (gh repo view --json nameWithOwner -q .nameWithOwner)
$latest = [ordered]@{
  version = $v; notes = $Notes; pub_date = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
  platforms = @{ "windows-x86_64" = @{ signature = $sig.Trim(); url = "https://github.com/$repo/releases/download/v$v/$asset" } }
}
[IO.File]::WriteAllText((Join-Path $out "latest.json"), ($latest | ConvertTo-Json -Depth 5))
gh release create "v$v" (Join-Path $out $asset) (Join-Path $out "latest.json") --title "Super Prompt $v" --notes $Notes

if ($LASTEXITCODE) { throw "Publishing the release failed" }
