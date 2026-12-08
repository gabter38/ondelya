# Compile la version écrite dans Cargo.toml et la publie sur GitHub, avec sa somme de contrôle.
# Elle sort en préversion : les copies installées ne la prennent qu'une fois signée
# (scripts/signer.sh <version> --stable).
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
cargo build --release --locked -p sonora
if ($LASTEXITCODE -ne 0) { throw 'la compilation a échoué' }
$out = Join-Path $target 'publication'
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item (Join-Path $target 'release\sonora.exe') (Join-Path $out 'Ondelya.exe') -Force
# L'installateur, compilé avec Inno Setup 6.
$iscc = @("${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw 'Inno Setup 6 est introuvable (winget install JRSoftware.InnoSetup)' }
$env:ONDELYA_VERSION = $version
$env:ONDELYA_DIST = (Resolve-Path $out).Path
$env:ONDELYA_EXE = Join-Path $env:ONDELYA_DIST 'Ondelya.exe'
& $iscc /Qp 'packaging\windows\ondelya.iss'
if ($LASTEXITCODE -ne 0) { throw "l'installateur n'a pas pu être compilé" }
$files = 'Ondelya-Setup.exe', 'Ondelya.exe' | ForEach-Object { Join-Path $out $_ }
$sums = $files | ForEach-Object { "$((Get-FileHash $_ -Algorithm SHA256).Hash.ToLower())  $(Split-Path $_ -Leaf)`n" }
[IO.File]::WriteAllText((Join-Path $out 'SHA256SUMS'), -join $sums)
gh release create "v$version" $files (Join-Path $out 'SHA256SUMS') --title "Ondelya $version" --notes-file "notes\$version.md" --target (git rev-parse HEAD) --prerelease
if ($LASTEXITCODE -ne 0) { throw 'la publication a échoué' }
