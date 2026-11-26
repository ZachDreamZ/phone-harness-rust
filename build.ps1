$ErrorActionPreference = "Continue"
$sdk = "C:\Program Files (x86)\Windows Kits\10\Lib\10.0.26100.0"
$dbg = "C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64"
$vc1 = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.44.35207\lib\x64"
$vc2 = "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Tools\MSVC\14.51.36231\lib\x64"
$env:LIB = "$sdk\um\x64;$sdk\ucrt\x64;$dbg;$vc1;$vc2"
$bin18 = "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Tools\MSVC\14.51.36231\bin\HostX64\x64"
$env:PATH = $bin18 + ";" + $env:PATH
$env:RUSTFLAGS = ""
Set-Location "D:\workspace\universal-phone-harness-rust"
cargo build --release
Write-Output ("BUILD_EXIT=" + $LASTEXITCODE)
