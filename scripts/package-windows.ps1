# Compila y empaqueta la versión de Cargo.toml para Windows (x64) como zip
# portable: se descomprime en cualquier carpeta y se ejecuta escenaria.exe.
#
#   dist/Escenaria-X.Y.Z-windows-x64.zip         la app
#   dist/Escenaria-X.Y.Z-windows-x64.zip.sha256  su suma
#
# Requiere la toolchain GNU de Rust (stable-x86_64-pc-windows-gnu) con su
# windres en el PATH (pone el icono). Sin firma de código: Windows SmartScreen
# avisará la primera vez que se abra.
#
# Uso: ./scripts/package-windows.ps1 [-SkipBuild]
param([switch] $SkipBuild)
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$name = "Escenaria-$version-windows-x64"
$zip = "dist/$name.zip"

# Sin Client ID de Twitch la app publicada no podría iniciar sesión en Twitch.
$hasTwitchId = $env:ESCENARIA_TWITCH_CLIENT_ID -or
    ((Test-Path .env.local) -and (Select-String -Path .env.local -Pattern '^ESCENARIA_TWITCH_CLIENT_ID=.+' -Quiet))
if (-not $hasTwitchId) {
    throw 'Falta ESCENARIA_TWITCH_CLIENT_ID (en el entorno o en .env.local)'
}

if (-not $SkipBuild) {
    # Sin esto, el ejecutable publicado lleva las rutas del equipo que lo compila
    # (y con ellas el nombre del usuario de Windows).
    $separator = [char] 0x1f
    $env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~", "--remap-path-prefix=$root=escenaria" -join $separator
    & cargo +stable-x86_64-pc-windows-gnu build --release --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo build falló' }
}

# El ejecutable carga WebView2Loader.dll sólo desde su propia carpeta (fuentes de
# navegador); crates/platform/build.rs la deja junto a él al compilar.
$files = @(
    'target/release/escenaria.exe',
    'target/release/WebView2Loader.dll',
    'LICENSE',
    'NOTICE.md',
    'TRADEMARKS.md',
    'THIRD_PARTY_LICENSES.md'
)
$missing = $files | Where-Object { -not (Test-Path $_) }
if ($missing) { throw "Faltan archivos: $($missing -join ', ')" }

$stage = "dist/$name"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force "$stage/Escenaria" | Out-Null
Copy-Item $files "$stage/Escenaria/"

Remove-Item -Force -ErrorAction SilentlyContinue $zip, "$zip.sha256"
Compress-Archive -Path "$stage/Escenaria" -DestinationPath $zip
Remove-Item -Recurse -Force $stage

$hash = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLowerInvariant()
# Mismo formato que `shasum -a 256`.
"$hash  $name.zip" | Set-Content -Encoding ascii -NoNewline "$zip.sha256"
Write-Host "Paquete: $zip"
Write-Host "SHA-256: $hash"
