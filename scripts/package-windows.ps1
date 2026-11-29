param()

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$target = Join-Path $repo 'target'
$dist = Join-Path $target 'dist'
$triple = 'x86_64-pc-windows-msvc'
$previousRustFlags = $env:RUSTFLAGS

Push-Location -LiteralPath $repo
try {
    $env:RUSTFLAGS = "$previousRustFlags -C target-feature=+crt-static".Trim()
    cargo build --locked --release --package player-app --target $triple --target-dir $target
    if ($LASTEXITCODE -ne 0) { throw 'Rust Player failed to build.' }

    $null = New-Item -ItemType Directory -Path $dist -Force
    $archive = Join-Path $dist 'RustPlayer-Windows-x64.zip'
    $app = Join-Path $target "$triple/release/rustplayer.exe"
    Compress-Archive -LiteralPath $app, 'START-HERE.txt', 'LICENSE' -DestinationPath $archive -Force
    Write-Output $archive
}
finally {
    $env:RUSTFLAGS = $previousRustFlags
    Pop-Location
}
