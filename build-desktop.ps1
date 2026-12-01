# Local Windows build for the AWC desktop client (Tauri 2 + FFmpeg).
#
# Prerequisites already installed on this machine:
#   - Node 22 + yarn 1.22
#   - Rust stable, default toolchain x86_64-pc-windows-msvc
#   - Visual Studio 2022 Build Tools (VCTools workload + Windows 11 SDK 10.0.26100)
#   - vcpkg at A:\tools\vcpkg with ffmpeg 8.1.2 installed for the x64-windows triplet
#     (built without the nvcodec feature, which needs the CUDA toolkit)
#   - libclang, taken from the Python "libclang" wheel, for bindgen
#
# Usage:  powershell -ExecutionPolicy Bypass -File .\build-desktop.ps1
# Output: CLIENT\tauri-client\src-tauri\target\release\bundle\nsis\*.exe

$ErrorActionPreference = "Stop"

$env:VCPKG_ROOT      = "A:\tools\vcpkg"
$env:VCPKGRS_TRIPLET = "x64-windows"
$env:LIBCLANG_PATH   = "C:\Users\21571\.workbuddy-ai\binaries\python\envs\default\Lib\site-packages\clang\native"
$env:Path            = "$env:USERPROFILE\.cargo\bin;$env:Path"

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$app  = Join-Path $root "CLIENT\tauri-client"
$src  = Join-Path $app  "src-tauri"

# tauri.conf.json lists the FFmpeg DLLs as bundle resources and resolves them
# relative to src-tauri, so they have to sit next to tauri.conf.json first.
$dlls = @(
    "avcodec-62.dll", "avdevice-62.dll", "avfilter-11.dll", "avformat-62.dll",
    "avutil-60.dll", "swresample-6.dll", "swscale-9.dll"
)
$bin = Join-Path $env:VCPKG_ROOT "installed\x64-windows\bin"
foreach ($dll in $dlls) {
    $from = Join-Path $bin $dll
    if (-not (Test-Path $from)) { throw "Missing $from - run: vcpkg install --triplet x64-windows" }
    Copy-Item $from $src -Force
}

Push-Location $app
try {
    yarn tauri build --bundles nsis
    if ($LASTEXITCODE -ne 0) { throw "tauri build failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}

$out = Join-Path $src "target\release\bundle\nsis"
Get-ChildItem $out -Filter *.exe | ForEach-Object {
    "{0}  ({1:N1} MB)" -f $_.FullName, ($_.Length / 1MB)
}
