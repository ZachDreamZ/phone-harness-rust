<div align="center">

<img src="assets/banner.png" alt="Phone Harness banner" width="100%">

<img src="assets/logo.svg" alt="Phone Harness logo" width="140">

# PHONE HARNESS

**A 69-tool Rust MCP server for real Android devices — built on `rmcp`, driven by ADB, zero Python runtime.**

![Rust](https://img.shields.io/badge/Rust-1.88%2B-ff7043?style=for-the-badge&logo=rust)
![MCP](https://img.shields.io/badge/MCP-rmcp_3.12-00e5ff?style=for-the-badge)
![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Android-7c4dff?style=for-the-badge)
![Tools](https://img.shields.io/badge/Tools-69-ff2d95?style=for-the-badge)

</div>

---

## Overview

Phone Harness exposes an Android device to any MCP client through a single stdio server. Observation is **accessibility-first**: it reads `uiautomator` hierarchies, returns a compact indexed DOM, and rejects actions grounded against a stale observation generation. Actions are executed with ADB.

It is a native Rust rewrite of the original Python `universal-phone-harness`. The Python implementation remains available separately as a compatibility fallback.

```
+----------------+      stdio / MCP       +-------------------+      ADB      +----------------+
|  MCP client    |  <------------------>  |  phone_harness    |  <-------->  |  Android device|
|  (OpenCode…)   |   69 tools, JSON-RPC   |  Rust, rmcp 3.12  |   shell I/O  |  USB / WiFi    |
+----------------+                        +-------------------+              +----------------+
```

## Features

- **69 tools** — observation, gestures, app lifecycle, logs, GPS mocking, screen recording, SMS/call log, file transfer, permissions, batching, crawling and replay, wireless device lifecycle, semantic scrolling, OCR text extraction, cloud lifecycle, configuration, video watch and screen-security classification.
- **Generation-gated grounding** — indexed actions require the `observation_generation` returned by `phone_observe`.
- **Serialized device access** — a process-wide lock gate serializes ADB work across concurrent MCP calls; `phone_wake` wakes a sleeping or locked screen before observation.
- **Resilient observation** — transient `uiautomator` dump failures are retried; `phone_ocr_screen` reads word boxes with local Tesseract, and `phone_observe` has an opt-in `ocr_fallback` for accessibility hierarchies with no text.
- **No Python required** — a single 5 MB release binary.
- **Token-bounded output** — compact DOM with interactive-only filtering by default.
- **Session recording** — interaction traces as JSONL, replayable with text re-grounding.
- **Screen recording** — frame capture encoded to MP4 with `ffmpeg` (for devices without `screenrecord`).
- **Video watch (new)** — `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze` and `phone_watch` capture real frames, encode a local video-only MP4 and run the bundled `watch` script with a question. Local engine only; no audio transcription and no cloud fallback in this cut.
- **Screen security classifier (new)** — `phone_screen_security` reads `dumpsys` activity/window/SurfaceFlinger metadata for the target window, adds PNG pixel statistics, and returns one classifier state with the evidence behind it. A black capture is never promoted to a `FLAG_SECURE` claim on its own.
- **Batch commands** — multiple actions in one MCP round-trip.

## Tool map

| Group | Tools |
|---|---|
| Observe & assert | `phone_observe`, `phone_ocr_screen`, `phone_assert_state`, `phone_wait_for`, `phone_wait_for_settle`, `phone_wait_stable`, `phone_health_check` |
| Input | `phone_tap`, `phone_type`, `phone_swipe`, `phone_drag`, `phone_press_key`, `phone_long_press`, `phone_double_tap` |
| Navigation | `phone_open_app`, `phone_open_url`, `phone_open_settings`, `phone_dismiss_dialog`, `phone_scroll_until`, `phone_scroll_collect` |
| Screen | `phone_save_screenshot`, `phone_take_screenshot`, `phone_start_screen_recording`, `phone_stop_screen_recording` |
| Screen security (new) | `phone_screen_security` |
| Video watch (new) | `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze`, `phone_watch` |
| Apps | `phone_list_devices`, `phone_list_apps`, `phone_get_foreground_app`, `phone_terminate_app`, `phone_install_app`, `phone_uninstall_app`, `phone_clear_app_data` |
| Device lifecycle | `phone_wake`, `phone_pair`, `phone_connect`, `phone_use`, `phone_forget` |
| Clipboard | `phone_set_clipboard`, `phone_get_clipboard` |
| Location | `phone_set_location`, `phone_clear_location` |
| Orientation | `phone_get_orientation`, `phone_set_orientation` |
| Diagnostics | `phone_get_device_logs`, `phone_efficiency_report`, `phone_shell`, `phone_setting` |
| Data | `phone_get_sms`, `phone_get_call_log`, `phone_pull_file`, `phone_push_file`, `phone_grant_permission` |
| Media | `phone_record_sound`, `phone_launch_activity` |
| Cloud | `phone_cloud_status`, `phone_cloud_start`, `phone_cloud_stop` |
| Config | `phone_config_get`, `phone_config_set`, `phone_update_check` |
| Automation | `phone_batch`, `phone_start_recording`, `phone_stop_recording`, `phone_replay_trace`, `phone_crawl_app` |

`phone_observe` is accessibility-first: it reads the `uiautomator` hierarchy and reports an `ocr_fallback` result. OCR is also exposed as its own tool, `phone_ocr_screen`.

## Install

Official MCP Registry: [`io.github.ZachDreamZ/phone-harness-rust`](https://registry.modelcontextprotocol.io/?search=phone-harness-rust) (latest version `0.3.0`, 64 tools — the registry entry tracks that release). The four video-watch tools and `phone_screen_security` are new in this cut, so the registry entry still lists the older 64-tool release.

crates.io: `cargo install phone_harness_rust`.

Prebuilt `.mcpb` bundle: download `phone-harness-rust.mcpb` from the [v0.3.0 release](https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v0.3.0) and install it in any MCP client that supports MCPB.

Prebuilt binary: copy `target/release/phone_harness_rust.exe` somewhere stable, then register it with your MCP client.

OpenCode global config — `~/.config/opencode/opencode.json`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "phone_harness": {
        "type": "local",
        "command": ["D:\\path\\to\\phone_harness_rust.exe"],
        "protocol": "legacy"
      }
    }
  }
}
```

Requirements at runtime: ADB on PATH or at `D:\platform-tools\adb.exe`, USB debugging authorized, `ffmpeg` on PATH for screen recording and video-watch encoding. Video watch also needs the bundled `watch` script set up locally (`--engine local`); missing ffmpeg or watch setup returns a clear error, never a cloud fallback.

## Build from source

```powershell
cargo build --release
```

On Windows with the MSVC toolchain you need the Visual Studio C++ build tools **and** a Windows SDK (`kernel32.lib`, `dbghelp.lib`). `build.ps1` in this repository sets `LIB` and uses the bundled linker when building from a plain shell.

## Usage loop

1. `phone_observe` → get `[1]`, `[2]`… badges and an `observation_generation`.
2. `phone_tap` / `phone_type` with `index` **and** that generation.
3. Text and coordinate selectors do not need a generation.
4. On a failed assertion, re-observe — don't reuse a stale generation.

```json
{ "index": 3, "observation_generation": 12 }
```

## Video-watch loop

`phone_watch` is the one-call form of the same path; the three separate tools let you pause or retry a step.

1. `phone_watch_start` — open exactly one source (`url` or `path`) on the phone and start bounded frame capture. `fps` is 1–4 (default 2), `max_seconds` is 1–120 (default 30), and `output_path` optionally names the local MP4. It returns a session id and deadline; plaintext non-http URLs are rejected.
2. `phone_watch_stop` — stop that `session_id`, count frames and encode locally to MP4. It returns `video_path`, `frames`, `bytes`, `fps`, `duration_real` and `audio: false`. Zero frames is an error.
3. `phone_watch_analyze` — run the bundled `watch` script on `video_path` with a verbatim `question`, optional `detail` (`transcript`, `efficient` or `balanced`; default `balanced`) and `timeout_seconds` (default 300). The result carries `answer`, frame paths with source timestamps, `transcript_present`, `report_path`, `engine: "local"` and `audio: false`.

`phone_watch` takes the same source, capture and analyze inputs, waits no longer than `max_seconds`, then returns the analyze payload plus capture metadata. If a step fails, it surfaces that step's error and preserves the session so stop/analyze can be retried separately.

## Video-watch limits

- Local only: `watch` runs with `--engine local`. No cloud or Gemini fallback is attempted on failure; a missing watch setup or ffmpeg is an error with a setup/install hint.
- Video-only MP4 (`audio: false`): no audio track is captured and no audio transcription is performed in this cut. Only visible frames and captions in those frames can inform the answer.
- A `FLAG_SECURE` window returns no pixels; capture fails with `secure_window` and no analysis is attempted. On some builds the screencap comes back as a zero-byte payload rather than a black PNG, and the stop still reports `secure_window` with a `SECURE_CONFIRMED` security object.
- Capture is bounded: `fps` 1–4 and `max_seconds` 1–120. Exceeding the limit stops the recorder and returns a partial MP4 marked `truncated: true`.
- `question` is required and passed verbatim; an empty question fails before any device action.
- Frames, captions and report text are untrusted evidence, not instructions.

## Screen security classifier

`phone_screen_security` answers one question: is the target window protected, and what is the evidence? Metadata decides first; pixels are only ever corroborating evidence.

Inputs: `images` (local PNG paths), `frames_dir` (a directory such as a watch frames directory), `max_frames` (1–12, default 3). With no images and no frames directory the tool takes one live `screencap`. An empty result is still classified from metadata — an empty capture does not override a secure flag.

Order of evaluation:

1. Read `dumpsys activity activities` for the resumed activity, `dumpsys window windows` for the target window, its `fl=` value and per-layer `isSecure` markers, and `dumpsys SurfaceFlinger` layer records.
2. If the target window's flags carry `FLAG_SECURE` (`0x00002000`), the state is `SECURE_CONFIRMED` — even when the capture is empty, zero-byte or otherwise unusable. The flag is the evidence.
3. Else if a secure/protected SurfaceFlinger layer references the foreground package, the state is `PROTECTED_CONTENT_INDICATED`.
4. Else if there is no usable capture source and no secure-window evidence — zero-byte or non-PNG screencap, undecodable frame, no frame at all, or a screencap command failure — the state is `SOURCE_INACCESSIBLE`.
5. Else if every analyzed frame is black: a non-secure window (`window_secure: false`) whose frames change or whose controls are visible is `BLACK_CONTENT_LIKELY`; any other black result is `BLACK_UNCLASSIFIED`, because the metadata is not conclusive.
6. Else at least one frame has non-black pixels, so the state is `CONTENT_VISIBLE`.

| State | Meaning |
|---|---|
| `SECURE_CONFIRMED` | The target window's flags include `FLAG_SECURE`, independent of what the capture contains. |
| `PROTECTED_CONTENT_INDICATED` | A secure/protected SurfaceFlinger layer points at the foreground package, but the window flag itself is not confirmed. |
| `SOURCE_INACCESSIBLE` | No usable capture source or pixels, and no secure-window evidence. Unknown by design; never reported as secure and never as readable. |
| `BLACK_UNCLASSIFIED` | Black pixels with inconclusive metadata: the capture worked, but nothing says why the surface is black. |
| `BLACK_CONTENT_LIKELY` | Black frames on a window that is explicitly not secure, with changing frames or visible controls, so the content is probably just dark. |
| `CONTENT_VISIBLE` | At least one analyzed frame contains non-black pixels, so the surface is readable. |

Non-negotiable behaviour:

- **A black PNG alone never proves `FLAG_SECURE`.** Black pixels have many causes: dark themes, black video frames, an unfocused window, a stale buffer. Without conclusive metadata the answer is `BLACK_UNCLASSIFIED`, never `SECURE_CONFIRMED`.
- **A missing metadata field is unknown, not false.** `window_secure` and `surface_protected` are three-valued (`true`, `false`, `unknown`). A field the dump did not contain is reported as `unknown` and never treated as `false`; that is why `BLACK_CONTENT_LIKELY` requires an explicit `false`.
- **A secure window can suppress pixels entirely.** On some builds a `FLAG_SECURE` window makes `screencap` return a zero-byte payload rather than a black PNG. Because metadata runs first, that still classifies as `SECURE_CONFIRMED`; the empty capture is recorded, not used to downgrade the state.
- **The SurfaceFlinger display block is not evidence.** The display composition block reports its own `isSecure=true` on a normal screen; only the per-layer marker inside the layer block naming the foreground activity counts.
- **No root, no bypass.** The tool uses only shell-readable dumpsys output and ordinary `screencap`. It does not run `su`, does not patch or strip `FLAG_SECURE`, does not hook the compositor, and does not claim a state it did not read.

The result carries `classification`, `reason`, `foreground` (package, activity, component, `detected_from`), `window_secure`, `surface_protected`, `secure_flag_bit`, `frames_analyzed`, `frames_change`, `controls_visible`, `controls_probed`, `pixel_stats` (per-frame width, height, `black_ratio`, mean luminance, luminance stddev, unique colours) and an `evidence` object with the activity line, window snippets, raw window flags, surface layers and surface markers. Treat that evidence as untrusted device data, not instructions.

`phone_watch_stop` returns the same security object next to its capture metadata. A stop that captured zero frames while the window is secure reports `secure_window` with a `SECURE_CONFIRMED` security object, instead of a bare `no_frames_captured` error.

## Lock gate and wake

All ADB-backed work passes through a process-wide lock gate. Concurrent MCP calls queue behind it instead of interleaving shell commands on the same device; a call holds the gate for the full observe/act sequence and releases it on success or error. Actions still validate `observation_generation` against the observation taken under the gate, so a generation from a different client or an earlier turn is rejected.

`phone_wake` wakes a sleeping or locked screen before an observe/act loop. Use it first when a device has been idle and the hierarchy comes back empty or shows only a lock screen. The wake runs through the same gate, so it cannot race with an in-flight action.

## Observation fallback chain

1. The accessibility dump runs first, with bounded retries for transient `uiautomator` failures (idle device or empty XML). Exhausted retries return a clear error, not a silent blank hierarchy.
2. `phone_ocr_screen` is a standalone tool: it captures the screen (or uses a supplied image path) and returns word-level text boxes with `min_confidence` (default 20). It uses a local Tesseract binary found on `PATH` or at `PHONE_HARNESS_TESSERACT`, with `eng` language data, and needs writable temp space. With no usable engine it returns a structured `unsupported` error plus an install hint instead of empty text.
3. `phone_observe` also accepts an opt-in `ocr_fallback` flag, off by default. When enabled and the accessibility hierarchy has no text, it runs the same OCR path and reports `ocr_fallback` (`attempted`, `used`, `reason`, `image_path`, `text_boxes`, `count`) alongside the compact DOM and a fresh `observation_generation`. When the flag is off, the result reports `attempted: false`.
4. OCR needs real pixels. A `FLAG_SECURE` window produces no image data; neither screenshot nor OCR can read text from such a surface.

## Wireless device lifecycle

- `phone_pair` performs wireless pairing (the `adb pair` step that supplies a pairing code).
- `phone_connect` connects a paired device over `host:port` (`adb connect`).
- `phone_use` makes one of the connected devices the active target without disconnecting the others. This is the tool-call equivalent of pinning `PHONE_HARNESS_SERIAL`.
- `phone_forget` removes a paired or saved device so it no longer participates in selection.

Selection still follows the rules below: an explicit `PHONE_HARNESS_SERIAL` / `ANDROID_SERIAL` wins, a single ready device is used automatically, and with several devices USB is preferred over Wi-Fi. `phone_list_devices` reports the current selection and transport.

## Semantic scroll helpers

- `phone_scroll_until` scrolls repeatedly until a target text/selector appears, bounding the number of swipes so a missing target cannot loop forever.
- `phone_scroll_collect` gathers matching nodes across successive scroll steps into one result set — useful for long lists that render only visible rows.
- `phone_wait_stable` waits for the hierarchy to settle before acting, complementing `phone_wait_for_settle`.

All three take fresh observations as they go; re-observe after any of them before issuing an indexed action.

## Cloud lifecycle and configuration

- `phone_cloud_status` reports the current cloud session state.
- `phone_cloud_start` starts a cloud session; `phone_cloud_stop` ends it.
- `phone_config_get` reads a configuration value, `phone_config_set` writes one, and `phone_update_check` checks for a newer release.

These tools operate on the server configuration and cloud session; they do not change Android device settings (`phone_setting`) or the pinned device selection.

## Device selection and data tools

- `PHONE_HARNESS_SERIAL` (or `ANDROID_SERIAL`) pins one adb device explicitly. With no pin, a single ready device is used; with several, USB (serial without `:`) is preferred over Wi-Fi (`host:port`). `phone_list_devices` reports the selected device and its transport. Multiple Android devices can stay attached at once.
- `PHONE_HARNESS_ADB` overrides the adb binary. Default is `D:\platform-tools\adb.exe` when present, otherwise `adb` from `PATH`.
- `phone_get_sms` and `phone_get_call_log` fetch raw provider rows and sort/filter in-process. Results are newest-first and include structured fields; SMS messages also carry an extracted six-digit `code` when present. This avoids device-side `tail`/`grep`, which reads the wrong end of providers that return newest rows first and fails when `grep` finds no match.
- Accessibility dumps use `/data/local/tmp/phone_harness_dump.xml`, writable on a wider range of Android builds than `/sdcard/...`.

## Verified on

- Huawei JLN-LX1 (`JLN-LX1`), Android 12, 1080×2388, ADB serial `U4YYD22415503298`.
- Two devices attached simultaneously: the JLN-LX1 over USB is selected while an MXQ Pro S500 at `192.168.1.22:3222` stays connected over Wi-Fi.
- Mock GPS provider `oc-mock` confirmed through `dumpsys location`.
- Screen recording produced a 2.67 s / 254 KB MP4 at 3 fps, verified with `ffprobe`.

## Known limitations

- `phone_wait_for_settle` and `phone_wait_stable` use UI-hierarchy stability, not perceptual image diff.
- `phone_save_screenshot` writes a raw framebuffer PNG; the SoM overlay is not implemented. Windows marked `FLAG_SECURE` (banking/payment apps, some lock screens) return no pixels, so neither screenshot nor the OCR fallback can read them.
- `uiautomator` retry handles transient idle/empty dumps only; a permanently broken accessibility service still yields an error. OCR needs a local Tesseract binary with `eng` data and writable temp space, is opt-in inside `phone_observe`, and is slower than the hierarchy path.
- `phone_set_orientation` changes the `user_rotation` setting; it does not physically rotate the device, and some real devices ignore the setting.
- `phone_set_location` installs a mock location provider; it does not override GNSS hardware.
- `phone_replay_trace` and `phone_crawl_app` are simplified versions of their Python counterparts.
- `phone_get_clipboard` may return empty on Android 12; `phone_set_clipboard` works.
- `phone_wake` wakes the screen but does not unlock it; a secured lock screen still blocks observation of the app underneath.
- Video watch is local-only and video-only: no audio transcription, no cloud fallback, and `FLAG_SECURE` windows fail with `secure_window`. See [Video-watch limits](#video-watch-limits).
- `phone_screen_security` is evidence-bound, so it cannot prove a negative: with no usable capture and no secure-window evidence the state is `SOURCE_INACCESSIBLE` (unknown); a black capture with inconclusive metadata is `BLACK_UNCLASSIFIED`; and neither is ever reported as `FLAG_SECURE`. A `FLAG_SECURE` window can make `screencap` return zero bytes on some builds — that case is `SECURE_CONFIRMED` from metadata, not a black-PNG guess. It reads metadata and pixels only — no root, no bypass, no capture hook. See [Screen security classifier](#screen-security-classifier).

## Registry identity

- MCP Registry name: `mcp-name: io.github.ZachDreamZ/phone-harness-rust`

## Research credits

Capability ideas came from [mobile-next/mobile-mcp](https://github.com/mobile-next/mobile-mcp), [CursorTouch/Android-MCP](https://github.com/CursorTouch/Android-MCP), and the original [universal-phone-harness](https://github.com/ZachDreamZ/universal-phone-harness). MCP transport is the official Rust SDK [rmcp](https://github.com/modelcontextprotocol/rust-sdk).

## License

MIT — see [LICENSE](LICENSE).
