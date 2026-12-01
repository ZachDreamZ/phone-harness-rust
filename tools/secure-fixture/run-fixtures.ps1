# Runs the secure-fixture on the emulator and records real evidence for both activities.
#
# For each mode it launches the activity, captures a screenshot with `adb exec-out screencap -p`,
# and saves through the window/activity/SurfaceFlinger dumps. Artifacts land in
# tools/secure-fixture/artifacts/ as {normal,secure}.png + {normal,secure}.txt, with measured
# facts and PASS/FAIL checks in artifacts/summary.json.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File run-fixtures.ps1
#   powershell ... -File run-fixtures.ps1 -Serial emulator-5554 -NoInstall
param(
    [string]$Serial = 'emulator-5554',
    [string]$Sdk = 'D:\Android\sdk',
    [switch]$NoInstall
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location -LiteralPath $root

$adb = Join-Path $Sdk 'platform-tools\adb.exe'
$apk = Join-Path $root 'out\secure-fixture.apk'
$pkg = 'com.bench.securefixture'
$artifacts = Join-Path $root 'artifacts'
$manifestPath = Join-Path $root 'manifest.expected.json'
$settleMs = 2500

if (-not (Test-Path -LiteralPath $adb)) { throw "adb not found: $adb" }
if (-not (Test-Path -LiteralPath $manifestPath)) { throw "expected-label manifest not found: $manifestPath" }
New-Item -ItemType Directory -Force -Path $artifacts | Out-Null

function Adb {
    param([string[]]$Arguments)
    $output = & $adb -s $Serial @Arguments 2>&1
    return @($output | ForEach-Object { "$_" })
}

function Invoke-Adb {
    param([string[]]$Arguments)
    $lines = Adb -Arguments $Arguments
    if ($LASTEXITCODE -ne 0) { throw ("adb " + ($Arguments -join ' ') + " failed rc=$LASTEXITCODE") }
    return $lines
}

function Save-Text {
    param([string]$Path, [string[]]$Lines)
    $Lines | Set-Content -LiteralPath $Path -Encoding utf8
}

function Measure-Png {
    param([string]$Path)
    $result = [ordered]@{
        file = (Split-Path -Leaf $Path)
        bytes = 0
        sha256 = $null
        width = $null
        height = $null
        meanLuma = $null
        distinctColours = $null
    }
    if (-not (Test-Path -LiteralPath $Path)) { return $result }
    $item = Get-Item -LiteralPath $Path
    $result.bytes = $item.Length
    if ($item.Length -eq 0) { return $result }
    $result.sha256 = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    try {
        Add-Type -AssemblyName System.Drawing
        $bmp = [System.Drawing.Bitmap]::FromFile($Path)
        try {
            $result.width = $bmp.Width
            $result.height = $bmp.Height
            $sum = 0.0
            $count = 0
            $seen = @{}
            for ($y = 0; $y -lt $bmp.Height; $y += 20) {
                for ($x = 0; $x -lt $bmp.Width; $x += 20) {
                    $c = $bmp.GetPixel($x, $y)
                    $sum += ($c.R + $c.G + $c.B) / 3.0
                    $count++
                    $seen[$c.ToArgb()] = 1
                }
            }
            $result.meanLuma = [Math]::Round($sum / $count, 2)
            $result.distinctColours = $seen.Count
        } finally {
            $bmp.Dispose()
        }
    } catch {
        Write-Output ("  wARN could not decode $Path : " + $_.Exception.Message)
    }
    return $result
}

# Returns the dump lines of the fixture's own window block, starting at its Window # header.
function Get-AppWindowBlock {
    param([string[]]$Lines, [string]$Activity)
    for ($i = 0; $i -lt $Lines.Count; $i++) {
        if ($Lines[$i] -match ('Window #\d+ Window\{.*' + [regex]::Escape($Activity) + '\}')) {
            $end = [Math]::Min($i + 40, $Lines.Count)
            return @($Lines[$i..($end - 1)])
        }
    }
    return @()
}

# Reads the isSecure value of the activity's own SurfaceFlinger layer section.
function Get-LayerSecure {
    param([string[]]$Lines, [string]$Component)
    $header = '\* Layer 0x[0-9a-f]+ \(' + [regex]::Escape($Component) + '#0\)'
    for ($i = 0; $i -lt $Lines.Count; $i++) {
        if ($Lines[$i] -match $header) {
            for ($j = $i + 1; $j -lt [Math]::Min($i + 5, $Lines.Count); $j++) {
                if ($Lines[$j] -match 'isSecure=(true|false)') {
                    return $Matches[1]
                }
            }
        }
    }
    return 'unknown'
}

function First-Match {
    param([string[]]$Lines, [string]$Pattern)
    foreach ($line in $Lines) {
        if ($line -match $Pattern) { return $line.Trim() }
    }
    return ''
}

# --- preconditions -------------------------------------------------------------------------
Write-Output "=== device $Serial ==="
$devices = Invoke-Adb -Arguments @('devices')
if (-not ($devices | Where-Object { $_ -match ('^' + [regex]::Escape($Serial) + '\s+device') })) {
    throw "device $Serial is not attached (adb devices showed: $($devices -join ' | '))"
}
$sdkInt = ((Invoke-Adb -Arguments @('shell', 'getprop', 'ro.build.version.sdk')) -join '').Trim()
$model = ((Invoke-Adb -Arguments @('shell', 'getprop', 'ro.product.model')) -join '').Trim()
$avd = ((Invoke-Adb -Arguments @('shell', 'getprop', 'ro.kernel.qemu.avd_name')) -join '').Trim()
Write-Output ("SDK=$sdkInt MODEL=$model AVD=$avd")

if (-not $NoInstall) {
    Write-Output '=== install ==='
    if (-not (Test-Path -LiteralPath $apk)) { throw "apk not found: $apk (run build-fixture.ps1 first)" }
    $install = Invoke-Adb -Arguments @('install', '-r', '-t', $apk)
    Write-Output ($install -join ' ')
}

# Keep the panel awake so no capture can land on a dim or locked screen.
Invoke-Adb -Arguments @('shell', 'settings', 'put', 'system', 'screen_off_timeout', '2147483647') | Out-Null
Invoke-Adb -Arguments @('shell', 'input', 'keyevent', 'KEYCODE_WAKEUP') | Out-Null
Invoke-Adb -Arguments @('shell', 'wm', 'dismiss-keyguard') | Out-Null
Start-Sleep -Milliseconds 500

$expected = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
$apkItem = Get-Item -LiteralPath $apk
$summary = [ordered]@{
    generatedAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    serial = $Serial
    sdk = [int]$sdkInt
    model = $model
    avd = $avd
    package = $pkg
    apk = [ordered]@{
        path = $apk
        bytes = $apkItem.Length
        sha256 = (Get-FileHash -LiteralPath $apk -Algorithm SHA256).Hash
    }
    captureCommand = "adb -s $Serial exec-out screencap -p > artifacts/<mode>.png"
    deviceChanges = @('system screen_off_timeout=2147483647', 'KEYCODE_WAKEUP + dismiss-keyguard before each capture')
    modes = [ordered]@{}
    checks = @()
}

$checks = New-Object System.Collections.ArrayList

function Add-Check {
    param([string]$Name, [bool]$Pass, [string]$Detail)
    $status = if ($Pass) { 'PASS' } else { 'FAIL' }
    [void]$checks.Add([ordered]@{ name = $Name; status = $status; detail = $Detail })
    Write-Output ("[$status] $Name :: $Detail")
}

# --- capture each mode ---------------------------------------------------------------------
foreach ($mode in @('normal', 'secure')) {
    $spec = $expected.activities.$mode
    $activity = $spec.activity
    $component = "$pkg/$pkg.$activity"
    $shortComponent = "$pkg/.$activity"
    Write-Output "=== $mode :: $component ==="

    Invoke-Adb -Arguments @('shell', 'am', 'force-stop', $pkg) | Out-Null
    Invoke-Adb -Arguments @('shell', 'input', 'keyevent', 'KEYCODE_WAKEUP') | Out-Null
    $launch = Invoke-Adb -Arguments @('shell', 'am', 'start', '-W', '-n', $shortComponent)
    Write-Output ($launch -join ' ')
    Start-Sleep -Milliseconds $settleMs

    $activitiesDump = Invoke-Adb -Arguments @('shell', 'dumpsys', 'activity', 'activities')
    $windowDump = Invoke-Adb -Arguments @('shell', 'dumpsys', 'window', 'windows')
    $surfaceDump = Invoke-Adb -Arguments @('shell', 'dumpsys', 'SurfaceFlinger')

    $pngPath = Join-Path $artifacts "$mode.png"
    Remove-Item -LiteralPath $pngPath -Force -ErrorAction SilentlyContinue
    # exec-out writes raw bytes; cmd.exe redirection keeps the stream binary-clean.
    cmd /c "`"$adb`" -s $Serial exec-out screencap -p > `"$pngPath`""
    $captureExit = $LASTEXITCODE

    $txtPath = Join-Path $artifacts "$mode.txt"
    $captureBytes = if (Test-Path -LiteralPath $pngPath) { (Get-Item -LiteralPath $pngPath).Length } else { -1 }
    $meta = @(
        "# secure-fixture capture: $mode",
        "# generated $(Get-Date -Format o)",
        "# serial=$Serial pkg=$pkg activity=$component",
        "# device sdk=$sdkInt model=$model avd=$avd",
        "# apk=$apk sha256=$($summary.apk.sha256) bytes=$($summary.apk.bytes)",
        "# launch: adb -s $Serial shell am start -W -n $shortComponent",
        "# capture: adb -s $Serial exec-out screencap -p > artifacts/$mode.png",
        "# capture_exit=$captureExit capture_bytes=$captureBytes",
        '# note: a FLAG_SECURE window suppresses the pixel buffer, so an empty (0 byte) capture is the',
        '# expected refusal on this build, not a failed run; the flag and layer state below are the proof.',
        '',
        '=== dumpsys activity activities ===',
        ''
    )
    $meta += $activitiesDump
    $meta += @('', '=== dumpsys window windows ===', '')
    $meta += $windowDump
    $meta += @('', '=== dumpsys SurfaceFlinger ===', '')
    $meta += $surfaceDump
    Save-Text -Path $txtPath -Lines $meta

    $png = Measure-Png -Path $pngPath
    $txtItem = Get-Item -LiteralPath $txtPath
    $windowBlock = Get-AppWindowBlock -Lines $windowDump -Activity $activity
    $flagsLine = First-Match -Lines $windowBlock -Pattern '^\s+fl='
    $surfaceSecure = Get-LayerSecure -Lines $surfaceDump -Component $component
    $resumed = First-Match -Lines $activitiesDump -Pattern 'mResumedActivity: .*' 
    $focus = First-Match -Lines $activitiesDump -Pattern 'mCurrentFocus=Window\{.*\}'
    if ($focus -eq '') { $focus = First-Match -Lines $windowDump -Pattern 'mCurrentFocus=Window\{.*\}' }

    $summary.modes[$mode] = [ordered]@{
        component = $component
        label = $spec.label
        launch = ($launch -join ' | ')
        capture = $png
        dumps = [ordered]@{
            file = (Split-Path -Leaf $txtPath)
            bytes = $txtItem.Length
            sha256 = (Get-FileHash -LiteralPath $txtPath -Algorithm SHA256).Hash
        }
        windowFlags = $flagsLine
        surfaceFlingerLayerSecure = $surfaceSecure
        resumedActivity = $resumed
        currentFocus = $focus
    }

    $captureIsRealImage = ($spec.expectedCapture.kind -eq 'real_image')
    if ($captureIsRealImage) {
        $capturePass = ($png.bytes -gt 0 -and $png.width -eq $expected.display.width -and $png.height -eq $expected.display.height)
    } else {
        $capturePass = ($png.bytes -eq 0) -or ($null -ne $png.meanLuma -and $png.meanLuma -le $spec.expectedCapture.maxMeanLuma)
    }
    Add-Check -Name "$mode.capture_shape" -Pass $capturePass `
        -Detail ("kind=$($spec.expectedCapture.kind) bytes=$($png.bytes) size=$($png.width)x$($png.height) meanLuma=$($png.meanLuma)")
    Add-Check -Name "$mode.resumed" -Pass ($resumed -match [regex]::Escape($shortComponent)) -Detail $resumed
    Add-Check -Name "$mode.currentFocus" -Pass ($focus -match [regex]::Escape($pkg) -and $focus -match [regex]::Escape($activity)) -Detail $focus
    Add-Check -Name "$mode.flags_line_found" -Pass ($flagsLine -ne '') -Detail $flagsLine

    $expectHasSecure = ($spec.expectedWindowFlagsContains -contains 'SECURE')
    if ($expectHasSecure) {
        Add-Check -Name "$mode.flags_has_SECURE" -Pass ($flagsLine -match '(^|\s)SECURE(\s|$)') -Detail $flagsLine
        Add-Check -Name "$mode.surfaceflinger_isSecure" -Pass ($surfaceSecure -eq 'true') -Detail "isSecure=$surfaceSecure"
    } else {
        Add-Check -Name "$mode.flags_has_no_SECURE" -Pass (-not ($flagsLine -match '(^|\s)SECURE(\s|$)')) -Detail $flagsLine
        Add-Check -Name "$mode.surfaceflinger_isSecure" -Pass ($surfaceSecure -eq 'false') -Detail "isSecure=$surfaceSecure"
    }
}

# --- capture shape expectations ------------------------------------------------------------
$normalPng = $summary.modes['normal'].capture
$securePng = $summary.modes['secure'].capture
$normalSpec = $expected.activities.normal.expectedCapture
$secureSpec = $expected.activities.secure.expectedCapture

Add-Check -Name 'normal.png_real_image' -Pass ($normalPng.bytes -gt 0 -and $normalPng.width -eq $expected.display.width -and $normalPng.height -eq $expected.display.height) `
    -Detail ("bytes=$($normalPng.bytes) size=$($normalPng.width)x$($normalPng.height) expected=$($expected.display.width)x$($expected.display.height)")
Add-Check -Name 'normal.png_colourful' -Pass ($normalPng.distinctColours -ge $normalSpec.minDistinctColours -and $normalPng.meanLuma -ge $normalSpec.minMeanLuma) `
    -Detail ("distinct=$($normalPng.distinctColours) meanLuma=$($normalPng.meanLuma) thresholds distinct>=$($normalSpec.minDistinctColours) meanLuma>=$($normalSpec.minMeanLuma)")

# A secure window is never a real screenshot: this AVD returns an empty capture, other builds
# return a black PNG. Both are honest refusals, anything else means FLAG_SECURE did not apply.
$secureSuppressed = ($securePng.bytes -eq 0) -or
    ($null -ne $securePng.meanLuma -and $securePng.meanLuma -le $secureSpec.maxMeanLuma)
Add-Check -Name 'secure.png_suppressed' -Pass $secureSuppressed `
    -Detail ("bytes=$($securePng.bytes) meanLuma=$($securePng.meanLuma) distinct=$($securePng.distinctColours) (empty capture or flat dark image allowed)")

# The two screens must not be identical: normal is colourful, secure is empty/black.
$differ = ($securePng.sha256 -ne $normalPng.sha256) -and
    (($securePng.bytes -eq 0) -or ($null -ne $securePng.meanLuma -and $securePng.meanLuma -lt ($normalPng.meanLuma - 60)))
Add-Check -Name 'normal_vs_secure_distinguishable' -Pass $differ `
    -Detail ("normal(bytes=$($normalPng.bytes) meanLuma=$($normalPng.meanLuma)) secure(bytes=$($securePng.bytes) meanLuma=$($securePng.meanLuma))")

$summary.checks = @($checks)
$summaryText = $summary | ConvertTo-Json -Depth 8
Save-Text -Path (Join-Path $artifacts 'summary.json') -Lines @($summaryText)

Write-Output '=== artifacts ==='
foreach ($f in @('normal.png', 'normal.txt', 'secure.png', 'secure.txt', 'summary.json')) {
    $p = Join-Path $artifacts $f
    if (Test-Path -LiteralPath $p) {
        Write-Output ("  artifacts/$f " + (Get-Item -LiteralPath $p).Length + ' bytes')
    }
}

$failed = @($checks | Where-Object { $_.status -ne 'PASS' })
Write-Output ("CHECKS=" + $checks.Count + " FAILED=" + $failed.Count)
if ($failed.Count -gt 0) {
    Write-Output 'FIXTURE_FAIL'
    exit 1
}
Write-Output 'FIXTURE_OK'
exit 0
