# secure-fixture

A minimal Android app that renders one animated colour pattern in two activities so the only
difference between them is `WindowManager.LayoutParams.FLAG_SECURE`. It exists to give the
phone-harness secure-window classifier real normal-vs-secure evidence on an emulator, with no
root, no capture bypass, and no pre-recorded labels.

## What is in here

| Path | Purpose |
| --- | --- |
| `AndroidManifest.xml` | package `com.bench.securefixture`, both activities exported |
| `res/values/strings.xml` | app and activity labels used by `manifest.expected.json` |
| `src/com/bench/securefixture/PatternView.java` | the shared animated pattern (32 hue bands + sweeping bar) |
| `src/com/bench/securefixture/NormalActivity.java` | same pattern, no secure flag |
| `src/com/bench/securefixture/SecureActivity.java` | same pattern under `FLAG_SECURE` |
| `build-fixture.ps1` | aapt2 -> javac -> d8 -> zip -> zipalign -> apksigner, no Gradle |
| `run-fixtures.ps1` | launches both, captures screencap + dumps, asserts the manifest |
| `manifest.expected.json` | expected flags, layer state, capture shape and labels |
| `artifacts/` | `{normal,secure}.png`, `{normal,secure}.txt`, `summary.json` from the last run |

## Build and run

```
powershell -NoProfile -ExecutionPolicy Bypass -File build-fixture.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File run-fixtures.ps1
```

`build-fixture.ps1` needs `build-tools;30.0.3` and `platforms;android-30` plus a JDK 17. The debug
keystore is generated into `build/` on first run.

`run-fixtures.ps1` installs the APK unless `-NoInstall` is passed, wakes the device, dismisses the
keyguard and pins `screen_off_timeout` so no capture can land on a locked or dimmed screen. It then
launches each activity, waits for the frame, runs `adb exec-out screencap -p`, and saves
`dumpsys activity activities`, `dumpsys window windows` and `dumpsys SurfaceFlinger` into one text
file per mode. `CHECKS=n FAILED=0` / `FIXTURE_OK` with exit code 0 means every expectation held.

## What the artifacts prove

- `normal.png` — a real 1080x1920 frame of the animated pattern (mean luma ~134, ~39 sampled
  colours). `normal.txt` shows `fl=` without `SECURE` and `isSecure=false` on the fixture layer.
- `secure.png` — **0 bytes on this AVD**: `screencap` returns no pixel buffer for a secure window
  instead of a black PNG. `secure.txt` shows `fl=... SECURE ...` on the window and `isSecure=true`
  on the fixture layer, with `mResumedActivity`/`mCurrentFocus` on `SecureActivity` at capture time.
  A black PNG from another build is equally valid; anything readable is a failure.
- `summary.json` — measured values plus every PASS/FAIL check, written by the run itself.

## Limits

- Capture refusal is verified on `emulator-5554` (AVD `mira_phone`, API 30, x86_64). A device that
  returns a uniformly black PNG instead of an empty one is also correct; both are accepted.
- The fixture proves how a secure window looks to `screencap`. It does not attempt, and must not be
  used for, reading secure content.
- `KEEP_SCREEN_ON` is set in both activities so the panel never dims mid-capture. It is not a
  security flag and does not appear in the secure flag check.
