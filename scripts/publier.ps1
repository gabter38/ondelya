# Compile la version écrite dans Cargo.toml et la publie sur GitHub, avec sa somme de contrôle.
# Les copies installées la prennent à leur prochain lancement.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
# Les chemins de la machine de compilation ne partent pas dans l'exécutable.
$env:RUSTFLAGS = "--remap-path-prefix=$((Get-Location).Path)=ondelya --remap-path-prefix=$env:USERPROFILE=~"
cargo build --release --locked -p sonora
if ($LASTEXITCODE -ne 0) { throw 'la compilation a échoué' }
$out = Join-Path $target 'publication'
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item (Join-Path $target 'release\sonora.exe') (Join-Path $out 'Ondelya.exe') -Force
$sum = (Get-FileHash (Join-Path $out 'Ondelya.exe') -Algorithm SHA256).Hash.ToLower()
[IO.File]::WriteAllText((Join-Path $out 'SHA256SUMS'), "$sum  Ondelya.exe`n")
gh release create "v$version" (Join-Path $out 'Ondelya.exe') (Join-Path $out 'SHA256SUMS') --title "Ondelya $version" --notes "Ondelya $version" --target (git rev-parse HEAD)
if ($LASTEXITCODE -ne 0) { throw 'la publication a échoué' }