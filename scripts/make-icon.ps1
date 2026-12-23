# Genera los iconos de la app a partir de resources/icon.svg:
#
#   resources/windows/Escenaria.ico  ejecutable de Windows
#   docs/icon.png                    README
#
# Requiere ffmpeg en el PATH y Microsoft Edge (dibuja el SVG).
# Uso: ./scripts/make-icon.ps1
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
$svg = Join-Path $root 'resources/icon.svg'
$ico = Join-Path $root 'resources/windows/Escenaria.ico'
$readmeIcon = Join-Path $root 'docs/icon.png'
$masterSize = 1024
$readmeSize = 256
# Tamaños que usa Windows: barra de tareas, Explorador y accesos directos.
$icoSizes = 16, 24, 32, 48, 64, 128, 256

function Export-Master([string] $png, [string] $edgeProfile) {
    $edge = @(${env:ProgramFiles(x86)}, $env:ProgramFiles) |
        ForEach-Object { Join-Path $_ 'Microsoft/Edge/Application/msedge.exe' } |
        Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $edge) { throw 'No se encontró Microsoft Edge' }
    $edgeArgs = @(
        '--headless', '--disable-gpu', '--hide-scrollbars', '--force-device-scale-factor=1',
        '--default-background-color=00000000', "--window-size=$masterSize,$masterSize",
        "--user-data-dir=`"$edgeProfile`"", "--screenshot=`"$png`"", "`"$(([uri]$svg).AbsoluteUri)`""
    )
    Start-Process -FilePath $edge -ArgumentList $edgeArgs -Wait -WindowStyle Hidden
    if (-not (Test-Path $png)) { throw 'Edge no generó la imagen' }
}

function Get-ScaledPng([string] $source, [int] $size) {
    $png = Join-Path $work "$size.png"
    if (-not (Test-Path $png)) {
        & ffmpeg -hide_banner -loglevel error -y -i $source -vf "scale=${size}:${size}:flags=lanczos,format=rgba" $png
        if ($LASTEXITCODE -ne 0) { throw "ffmpeg falló con $size px" }
    }
    return , [IO.File]::ReadAllBytes($png)
}

# ICO: cabecera (6 bytes), una entrada de 16 bytes por imagen y los PNG detrás.
function Write-Ico([string] $source) {
    $images = foreach ($size in $icoSizes) { [pscustomobject]@{ Size = $size; Bytes = Get-ScaledPng $source $size } }
    $out = New-Object IO.MemoryStream
    $writer = New-Object IO.BinaryWriter $out
    $writer.Write([uint16]0); $writer.Write([uint16]1); $writer.Write([uint16]$images.Count)
    $offset = 6 + 16 * $images.Count
    foreach ($image in $images) {
        $side = if ($image.Size -ge 256) { 0 } else { $image.Size }  # 0 significa 256
        $writer.Write([byte]$side); $writer.Write([byte]$side)
        $writer.Write([byte]0); $writer.Write([byte]0)              # sin paleta
        $writer.Write([uint16]1); $writer.Write([uint16]32)         # planos, bits por píxel
        $writer.Write([uint32]$image.Bytes.Length); $writer.Write([uint32]$offset)
        $offset += $image.Bytes.Length
    }
    foreach ($image in $images) { $writer.Write([byte[]]$image.Bytes) }
    $writer.Flush()
    [IO.File]::WriteAllBytes($ico, $out.ToArray())
}

$work = Join-Path ([IO.Path]::GetTempPath()) "escenaria-icon-$PID"
New-Item -ItemType Directory -Force $work | Out-Null
try {
    $master = Join-Path $work 'master.png'
    Export-Master $master (Join-Path $work 'edge')
    Write-Ico $master
    [IO.File]::WriteAllBytes($readmeIcon, [byte[]](Get-ScaledPng $master $readmeSize))
    Write-Host "Iconos: $ico, $readmeIcon"
} finally {
    # Edge puede tardar un momento en soltar su perfil temporal.
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
