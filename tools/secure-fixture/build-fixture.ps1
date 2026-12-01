# Builds tools/secure-fixture into a signed debug APK with no Gradle:
# aapt2 compile/link -> javac -> d8 -> zip dex -> zipalign -> apksigner.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File build-fixture.ps1
param(
    [string]$Sdk = 'D:\Android\sdk',
    [int]$MinSdk = 21,
    [int]$TargetSdk = 30
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location -LiteralPath $root

$buildTools = Join-Path $Sdk 'build-tools\30.0.3'
$aapt2 = Join-Path $buildTools 'aapt2.exe'
$d8Jar = Join-Path $buildTools 'lib\d8.jar'
$apksignerJar = Join-Path $buildTools 'lib\apksigner.jar'
$zipalign = Join-Path $buildTools 'zipalign.exe'
$platformJar = Join-Path $Sdk 'platforms\android-30\android.jar'

# d8.bat / apksigner.bat bail out with rc=0 when the SDK tools/lib/find_java.bat helper is
# absent (cmdline-tools-only installs), so both are invoked through java directly.
foreach ($tool in @($aapt2, $d8Jar, $apksignerJar, $zipalign, $platformJar)) {
    if (-not (Test-Path -LiteralPath $tool)) {
        throw "missing tool: $tool (run sdkmanager install for build-tools;30.0.3 and platforms;android-30)"
    }
}

$build = Join-Path $root 'build'
$gen = Join-Path $build 'gen'
$classes = Join-Path $build 'classes'
$dexDir = Join-Path $build 'dex'
$resZip = Join-Path $build 'res.zip'
$unsigned = Join-Path $build 'unsigned.apk'
$aligned = Join-Path $build 'aligned.apk'
$outDir = Join-Path $root 'out'
$apk = Join-Path $outDir 'secure-fixture.apk'
$keystore = Join-Path $build 'debug.keystore'

foreach ($dir in @($build, $gen, $classes, $dexDir, $outDir)) {
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
}
Remove-Item -Force -ErrorAction SilentlyContinue $resZip, $unsigned, $aligned, $apk

Write-Output '=== aapt2 compile ==='
& $aapt2 compile --dir (Join-Path $root 'res') -o $resZip
if ($LASTEXITCODE -ne 0) { throw "aapt2 compile failed rc=$LASTEXITCODE" }

Write-Output '=== aapt2 link ==='
& $aapt2 link -o $unsigned -I $platformJar `
    --manifest (Join-Path $root 'AndroidManifest.xml') `
    --java $gen `
    --min-sdk-version $MinSdk --target-sdk-version $TargetSdk `
    $resZip
if ($LASTEXITCODE -ne 0) { throw "aapt2 link failed rc=$LASTEXITCODE" }

Write-Output '=== javac ==='
$sources = @(Get-ChildItem -LiteralPath (Join-Path $root 'src') -Recurse -Filter *.java |
    ForEach-Object { $_.FullName })
$sources += @(Get-ChildItem -LiteralPath $gen -Recurse -Filter *.java | ForEach-Object { $_.FullName })
& javac --release 8 -classpath $platformJar -d $classes @sources
if ($LASTEXITCODE -ne 0) { throw "javac failed rc=$LASTEXITCODE" }

Write-Output '=== d8 ==='
$classFiles = @(Get-ChildItem -LiteralPath $classes -Recurse -Filter *.class | ForEach-Object { $_.FullName })
& java -cp $d8Jar com.android.tools.r8.D8 --lib $platformJar --min-api $MinSdk --output $dexDir @classFiles
if ($LASTEXITCODE -ne 0) { throw "d8 failed rc=$LASTEXITCODE" }
$classesDex = Join-Path $dexDir 'classes.dex'
if (-not (Test-Path -LiteralPath $classesDex)) { throw 'd8 produced no classes.dex' }

Write-Output '=== zip classes.dex into apk ==='
Add-Type -AssemblyName System.IO.Compression.FileSystem
$dexBytes = [System.IO.File]::ReadAllBytes($classesDex)
$zip = [System.IO.Compression.ZipFile]::Open($unsigned, 'Update')
try {
    $existing = $zip.GetEntry('classes.dex')
    if ($existing) { $existing.Delete() }
    $entry = $zip.CreateEntry('classes.dex', [System.IO.Compression.CompressionLevel]::Optimal)
    $stream = $entry.Open()
    try { $stream.Write($dexBytes, 0, $dexBytes.Length) } finally { $stream.Dispose() }
} finally {
    $zip.Dispose()
}

Write-Output '=== keystore ==='
if (-not (Test-Path -LiteralPath $keystore)) {
    & keytool -genkeypair -keystore $keystore -storepass android -keypass android `
        -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 `
        -dname 'CN=Android Debug,O=Android,C=US'
    if ($LASTEXITCODE -ne 0) { throw "keytool failed rc=$LASTEXITCODE" }
}

Write-Output '=== zipalign ==='
& $zipalign -f -p 4 $unsigned $aligned
if ($LASTEXITCODE -ne 0) { throw "zipalign failed rc=$LASTEXITCODE" }

Write-Output '=== apksigner ==='
& java -jar $apksignerJar sign --ks $keystore --ks-pass 'pass:android' --key-pass 'pass:android' `
    --out $apk $aligned
if ($LASTEXITCODE -ne 0) { throw "apksigner sign failed rc=$LASTEXITCODE" }

& java -jar $apksignerJar verify --print-certs $apk | ForEach-Object { Write-Output $_ }
if ($LASTEXITCODE -ne 0) { throw "apksigner verify failed rc=$LASTEXITCODE" }

$hash = (Get-FileHash -LiteralPath $apk -Algorithm SHA256).Hash
$size = (Get-Item -LiteralPath $apk).Length
Write-Output ('APK_PATH=' + $apk)
Write-Output ('APK_SIZE=' + $size)
Write-Output ('APK_SHA256=' + $hash)
Write-Output 'BUILD_OK'
