<#
.SYNOPSIS
    Compiles and runs the C++20 Direct2D/DirectWrite/WIC PNG asset generator.
.DESCRIPTION
    Builds tools/assetgen/assetgen.cpp using MSVC + Windows 10/11 SDK and writes
    all raster PNG repository assets into assets/ with zero SVG or external tools.
#>
[CmdletBinding()]
param(
    [string]$OutDir = ""
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $repoRoot = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
    $OutDir = Join-Path $repoRoot "assets"
}

$vsRoots = @(
    "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools",
    "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools",
    "C:\Program Files\Microsoft Visual Studio\2022\Community",
    "C:\Program Files\Microsoft Visual Studio\2022\Professional",
    "C:\Program Files\Microsoft Visual Studio\2022\Enterprise"
)

$msvcDir = $null
foreach ($root in $vsRoots) {
    $vcBase = Join-Path $root "VC\Tools\MSVC"
    if (Test-Path $vcBase) {
        $latest = Get-ChildItem $vcBase -Directory | Sort-Object Name -Descending | Select-Object -First 1
        if ($latest -and (Test-Path (Join-Path $latest.FullName "bin\Hostx64\x64\cl.exe"))) {
            $msvcDir = $latest.FullName
            break
        }
    }
}
if (-not $msvcDir) {
    throw "MSVC x64 cl.exe not found under standard Visual Studio paths."
}

$sdkRoot = "C:\Program Files (x86)\Windows Kits\10"
$sdkVer = (Get-ChildItem (Join-Path $sdkRoot "Lib") -Directory | Sort-Object Name -Descending | Select-Object -First 1).Name
if (-not $sdkVer) {
    throw "Windows 10/11 SDK not found under $sdkRoot."
}

$env:INCLUDE = "$msvcDir\include;$sdkRoot\Include\$sdkVer\ucrt;$sdkRoot\Include\$sdkVer\um;$sdkRoot\Include\$sdkVer\shared"
$env:LIB = "$msvcDir\lib\x64;$sdkRoot\Lib\$sdkVer\ucrt\x64;$sdkRoot\Lib\$sdkVer\um\x64"
$cl = Join-Path $msvcDir "bin\Hostx64\x64\cl.exe"

$src = Join-Path $PSScriptRoot "assetgen.cpp"
$buildDir = Join-Path $env:TEMP "phone_harness_assetgen_build"
New-Item -ItemType Directory -Force -Path $buildDir | Out-Null
$exe = Join-Path $buildDir "assetgen.exe"
$obj = Join-Path $buildDir "assetgen.obj"

Write-Host "Building assetgen.cpp with MSVC ($msvcDir) + SDK $sdkVer..."
& $cl /nologo /utf-8 /std:c++20 /EHsc /O2 /W4 /DUNICODE /D_UNICODE $src "/Fo$obj" "/Fe$exe" /link d2d1.lib dwrite.lib windowscodecs.lib ole32.lib
if ($LASTEXITCODE -ne 0) {
    throw "C++ compilation failed with exit code $LASTEXITCODE"
}

Write-Host "Generating PNG assets into $OutDir..."
& $exe $OutDir
if ($LASTEXITCODE -ne 0) {
    throw "assetgen execution failed with exit code $LASTEXITCODE"
}
