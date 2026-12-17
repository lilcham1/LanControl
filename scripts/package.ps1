# Builds a release and assembles a portable folder + zip in dist\.
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
# It keeps a copy of WinDivert.lib that cargo does not see change.
cargo clean --release -p windivert-sys
# No paths of this PC in the app.
$env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~ --remap-path-prefix=$root=. -C link-arg=/PDBALTPATH:%_PDB%"
cargo build --release --bin lancontrol
$env:RUSTFLAGS = $null
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$name = "LanControl-$version-win-x64"
$out = Join-Path $root "dist\$name"
if (Test-Path $out) { Remove-Item $out -Recurse -Force }
New-Item -ItemType Directory -Force $out | Out-Null

Copy-Item target\release\lancontrol.exe $out
Copy-Item vendor\WinDivert\WinDivert.dll, vendor\WinDivert\WinDivert64.sys $out
Copy-Item vendor\WinDivert\LICENSE (Join-Path $out 'WinDivert-LICENSE.txt')
Copy-Item docs\USER-GUIDE.md (Join-Path $out 'README.md')

python scripts\licenses.py (Join-Path $out 'THIRD-PARTY-LICENSES.txt')
if ($LASTEXITCODE -ne 0) { throw 'licences failed' }

$zip = Join-Path $root "dist\$name.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path "$out\*" -DestinationPath $zip
Get-ChildItem $out | Format-Table Name, Length -AutoSize
"Packaged: $zip"
