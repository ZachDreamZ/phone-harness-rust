<div align="center">

<img src="assets/banner.png" alt="Phone Harness banner" width="100%">

<img src="assets/logo.svg" alt="Phone Harness logo" width="140">

# PHONE HARNESS v1.0.0

**An 89-tool Rust MCP server for real Android devices — native ADB TCP, persistent shell pools, fast view-hierarchy observation, pure-Rust Set-of-Marks PNGs, zero Python runtime.**

![Rust](https://img.shields.io/badge/Rust-1.88%2B-ff7043?style=for-the-badge&logo=rust)
![MCP](https://img.shields.io/badge/MCP-rmcp_3.12-00e5ff?style=for-the-badge)
![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Android-7c4dff?style=for-the-badge)
![Tools](https://img.shields.io/badge/Tools-89-ff2d95?style=for-the-badge)
![Version](https://img.shields.io/badge/Release-v1.0.0-00c853?style=for-the-badge)

</div>

---

## Overview

Phone Harness exposes one or more Android devices to any MCP client through a single stripped `4.66 MiB` stdio binary with zero extra runtime dependencies.

In **v1.0.0**, the hot path no longer spawns `adb.exe` subprocesses for every command. Instead, a native ADB daemon TCP client (`127.0.0.1:5037`) maintains a **persistent `exec:sh -c` worker pool** (4 workers per serial), parallel shell fan-out, native `shell,v2,raw:` exit-code channels, and native ADB `sync:` (`STAT`/`LIST`/`RECV`/`SEND`) file transfers — falling back to `adb.exe` CLI only if the daemon is unreachable or needs bootstrap.

```
+----------------+      stdio / MCP       +----------------------+   Native ADB TCP (5037)   +----------------+
|  MCP client    |  <------------------>  |    phone_harness     | <=======================> | Android device |
|  (OpenCode…)   |   89 tools, JSON-RPC   | Rust 2024, rmcp 3.12 | persistent shell + sync:  |  USB / Wi-Fi   |
+----------------+                        +----------------------+                           +----------------+
```

## Measured performance (`v1.0.0`)

Measured live via MCP JSON-RPC stdio (`phone_benchmark`, 5 iterations + full tool sweep) on **Huawei JLN-LX1** (`U4YYD22415503298`, Android 12, USB, active animated feed `com.ss.android.ugc.trill`):

| Probe | `v1.0.0` (Median / Avg) | Legacy baseline (`adb.exe` / `uiautomator`) | Notes |
|---|---:|---:|---|
| `host:devices-l` (native ADB TCP) | **0.32 ms** / 0.32 ms | ~80–150 ms (`adb.exe` spawn) | 0.24–0.41 ms range |
| Persistent shell round-trip (`echo`) | **26.6 ms** / 28.6 ms | ~120–250 ms (`adb.exe` spawn) | 22.0–40.6 ms, pooled `exec:sh -c` |
| Fast view-hierarchy observe (`dumpsys activity top`) | **275.2 ms** / 277.9 ms | **7,185.9 ms** / 7,828.9 ms (`uiautomator` on same live screen) | **26.1× faster median** (446 elements parsed) |
| Window-policy screen state | **70.4 ms** / 67.1 ms | ~450 ms (`dumpsys power` + `window`) | Single shell call |
| Native ADB `sync:STAT` / `sync:LIST` | **16.5 ms** / **21.4 ms** | ~150+ ms (`adb shell ls/stat`) | Zero shell quoting |
| Parallel `phone_device_info` (7 probes) | **368 ms** | Serial multi-call | 1 MCP round-trip |
| Resized screenshot (`max_width: 540`) | **413 KB** PNG (551 KB b64) | **1,164 KB** PNG (1,552 KB b64) | **64.5% smaller payload** |
| Pure-Rust SoM overlay (`include_som: true`) | **105 boxes**, 418 KB PNG | Unimplemented in `v0.3.0` | Bilinear resize + 5×7 pill badges |
| ADB CLI subprocess fallbacks in sweep | **0** (`104` spawns avoided) | 100% subprocess spawns | `transport: adb_tcp_persistent` |
| Release binary size (LTO + strip) | **4.66 MiB** (`4,882,432` B) | ~5.0 MiB (`v0.3.0`, 69 tools) | Smaller binary with +20 tools |

## What's new in `v1.0.0`

- **Native ADB TCP + Persistent Shell Pool (`src/adb.rs`)** — direct `127.0.0.1:5037` protocol (`host:devices-l`, `host:transport`, `exec:sh -c` persistent workers, `shell,v2,raw:`, `sync:STAT`/`LIST`/`RECV`/`SEND`, `host-serial:*:forward`, `reverse:*`), per-device TTL metadata caches, parallel `shell_parallel`, and `CREATE_NO_WINDOW` on Windows.
- **Fast View-Hierarchy Observation & DOM Diffing (`src/xml.rs`)** — `phone_observe` (`mode: "auto" | "fast" | "full" | "ocr"`) and `phone_observe_fast` parse `dumpsys activity top` view hierarchies with absolute bounds, `diff_only` structural deltas, FNV-1a DOM fingerprints, `resource_id` filtering, and automatic fallback to `uiautomator` when labels are missing.
- **Pure-Rust PNG Pipeline (`src/image.rs`)** — zero-dependency PNG decode/encode, bilinear `max_width` downscaling, rectangular `crop`, crisp Set-of-Marks (SoM) numbered bounding boxes (`include_som: true`), and 32×32 perceptual `frame_diff_score` powering visual `phone_wait_for_settle` and `phone_wait_for_change`.
- **Rich Parsers & Smart App Resolution (`src/parsers.rs`)** — 45+ Android keycodes (including modifiers and media keys), multi-line `content query` parser (fixes multiline SMS/call rows), notification extractor with OTP & currency amount parsing, fuzzy app alias/package resolver, hardware/battery/RAM/storage/network `device_info`, `app_info`, and `media_sessions`.
- **20 new power tools (69 → 89 total)** — fused `phone_act_and_observe`, `phone_observe_fast`, `phone_find_elements`, `phone_tap_ocr`, `phone_get_notifications`, `phone_clear_notifications`, `phone_content_query`, `phone_device_info`, `phone_app_info`, `phone_list_packages`, `phone_port_forward`, `phone_port_reverse`, `phone_broadcast`, `phone_media_control`, `phone_wait_for_change`, `phone_shell_batch`, `phone_file_ops`, `phone_screenshot`, `phone_key_combo`, and `phone_benchmark`.
- **Full backward compatibility** — all 69 existing tool names, core schemas, generation-gated grounding, video-watch pipeline, and evidence-bound `phone_screen_security` classifier remain intact.

## Tool map (89 tools)

| Group | Tools |
|---|---|
| Observe & assert (11) | `phone_observe`, **`phone_observe_fast`**, **`phone_find_elements`**, `phone_ocr_screen`, `phone_assert_state`, `phone_wait_for`, `phone_wait_for_settle`, `phone_wait_stable`, **`phone_wait_for_change`**, `phone_health_check`, **`phone_benchmark`** |
| Input & fused loops (10) | **`phone_act_and_observe`**, `phone_tap`, **`phone_tap_ocr`**, `phone_type`, `phone_swipe`, `phone_drag`, `phone_press_key`, **`phone_key_combo`**, `phone_long_press`, `phone_double_tap` |
| Navigation (6) | `phone_open_app`, `phone_open_url`, `phone_open_settings`, `phone_dismiss_dialog`, `phone_scroll_until`, `phone_scroll_collect` |
| Screen & SoM (5) | **`phone_screenshot`**, `phone_save_screenshot`, `phone_take_screenshot`, `phone_start_screen_recording`, `phone_stop_screen_recording` |
| Screen security (1) | `phone_screen_security` |
| Video watch (4) | `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze`, `phone_watch` |
| Apps & packages (9) | `phone_list_devices`, `phone_list_apps`, **`phone_list_packages`**, **`phone_app_info`**, `phone_get_foreground_app`, `phone_terminate_app`, `phone_install_app`, `phone_uninstall_app`, `phone_clear_app_data` |
| Notifications (2) | **`phone_get_notifications`**, **`phone_clear_notifications`** |
| Device & network (10) | **`phone_device_info`**, `phone_wake`, `phone_pair`, `phone_connect`, `phone_use`, `phone_forget`, **`phone_port_forward`**, **`phone_port_reverse`**, **`phone_broadcast`**, **`phone_media_control`** |
| Clipboard (2) | `phone_set_clipboard`, `phone_get_clipboard` |
| Location & orientation (4) | `phone_set_location`, `phone_clear_location`, `phone_get_orientation`, `phone_set_orientation` |
| Diagnostics & shell (5) | `phone_get_device_logs`, `phone_efficiency_report`, `phone_shell`, **`phone_shell_batch`**, `phone_setting` |
| Data & files (7) | `phone_get_sms`, `phone_get_call_log`, **`phone_content_query`**, `phone_pull_file`, `phone_push_file`, **`phone_file_ops`**, `phone_grant_permission` |
| Media & intents (2) | `phone_record_sound`, `phone_launch_activity` |
| Cloud (3) | `phone_cloud_status`, `phone_cloud_start`, `phone_cloud_stop` |
| Config (3) | `phone_config_get`, `phone_config_set`, `phone_update_check` |
| Automation (5) | `phone_batch`, `phone_start_recording`, `phone_stop_recording`, `phone_replay_trace`, `phone_crawl_app` |

New in `v1.0.0` are shown in **bold**.

## Install

- **Prebuilt `.mcpb` bundle**: download `phone-harness-rust.mcpb` from the [v1.0.0 release](https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.0) and install it in any MCP client supporting MCPB.
- **Prebuilt Windows binary**: download `phone_harness_rust-windows-x86_64.exe` from the [v1.0.0 release](https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.0) (verified against `SHA256SUMS.txt`).
- **Official MCP Registry**: [`io.github.ZachDreamZ/phone-harness-rust`](https://registry.modelcontextprotocol.io/?search=phone-harness-rust).
- **crates.io**: `cargo install phone_harness_rust`.

OpenCode global config — `~/.config/opencode/opencode.json`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "phone_harness": {
      "type": "local",
      "command": ["D:\\path\\to\\phone_harness_rust.exe"],
      "enabled": true
    }
  }
}
```

Runtime requirements: running ADB daemon (`127.0.0.1:5037`) or ADB binary on `PATH` / `D:\platform-tools\adb.exe` (`PHONE_HARNESS_ADB` overrides), USB/wireless debugging authorized, optional Tesseract (`PATH` or `PHONE_HARNESS_TESSERACT`) for OCR, optional `ffmpeg` on `PATH` for MP4 screen recording and local video-watch encoding.

## Build from source

```powershell
cargo build --release
```

On Windows with the MSVC toolchain you need the Visual Studio C++ build tools **and** a Windows SDK (`kernel32.lib`, `dbghelp.lib`). `build.ps1` in this repository sets `LIB` and uses the bundled linker when building from a plain shell.

## Usage loops

### Fast observe / act loop

1. `phone_observe` (`mode: "auto"`, optional `diff_only: true`) or `phone_observe_fast` → returns compact indexed DOM (`[1]`, `[2]`…) and `observation_generation`.
2. `phone_act_and_observe` executes an action (`tap`, `type`, `swipe`, `press_key`, `long_press`, `double_tap`, `open_app`) and returns the post-action observation + structural DOM diff in **one** MCP call.
3. Or issue standalone `phone_tap` / `phone_type` with `index` + `observation_generation` (text, `resource_id`, OCR, and coordinate selectors do not require a generation).
4. Use `phone_screenshot` (`max_width: 540`, `include_som: true`, optional `crop`) whenever visual grounding is needed without blowing token budgets.

### Video-watch loop

`phone_watch` is the one-call form of the same path; the three separate tools (`phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze`) let you pause or retry a step. Capture is local-only (`--engine local`), video-only (`audio: false`), bounded (`fps` 1–4, `max_seconds` 1–120), and refuses `FLAG_SECURE` windows cleanly with a `SECURE_CONFIRMED` security object.

### Screen security classifier

`phone_screen_security` classifies the foreground window using `dumpsys` activity/window/SurfaceFlinger metadata first and PNG pixel stats only as corroboration (`SECURE_CONFIRMED`, `PROTECTED_CONTENT_INDICATED`, `SOURCE_INACCESSIBLE`, `BLACK_UNCLASSIFIED`, `BLACK_CONTENT_LIKELY`, `CONTENT_VISIBLE`). A black PNG alone never proves `FLAG_SECURE`, missing metadata is reported as `unknown`, and no root or `FLAG_SECURE` bypass is performed.

## Device selection and data tools

- `PHONE_HARNESS_SERIAL` (or `ANDROID_SERIAL`) pins one ADB device explicitly. Otherwise a single ready device is used automatically, and with multiple devices USB is preferred over Wi-Fi (`host:port`).
- `PHONE_HARNESS_ADB` overrides the ADB binary path; `PHONE_HARNESS_ADB_HOST` / `PHONE_HARNESS_ADB_PORT` override the daemon TCP endpoint (`127.0.0.1:5037`).
- `phone_get_sms`, `phone_get_call_log`, and `phone_content_query` fetch raw Android content provider rows and parse multiline entries in-process (newest-first, with automatic OTP/code extraction).
- `phone_file_ops`, `phone_pull_file`, and `phone_push_file` use native ADB `sync:` over TCP when available, avoiding shell-quoting edge cases.

## Verified on

- **Huawei JLN-LX1** (`JLN-LX1`), Android 12 (API 31, `arm64-v8a`), 1080×2388 @ 480 dpi, USB serial `U4YYD22415503298`.
- `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets` (**80/80 unit & mock-TCP tests passed**), `cargo build --release` (stripped LTO binary, `4,882,432` bytes), and live MCP JSON-RPC stdio sweep across all 89 registered tools.

## Known limitations

- `FLAG_SECURE` windows (banking/payment apps, DRM video, some lock screens) suppress `screencap` pixels; screenshots, SoM, OCR, and video-watch cannot read pixels from them, and `phone_screen_security` reports `SECURE_CONFIRMED` from metadata without attempting any bypass.
- Fast view-hierarchy observation (`dumpsys activity top`) works natively for Android View trees and automatically falls back to `uiautomator` in `mode: "auto"` when labels are absent (e.g., Flutter/Unity/WebView canvases).
- OCR (`phone_ocr_screen`, `phone_tap_ocr`, and opt-in `ocr_fallback`) requires a local Tesseract binary with `eng` data and writable temp space.
- `phone_set_orientation` updates `user_rotation` (some OEM launchers ignore it); `phone_set_location` uses a mock location provider; `phone_get_clipboard` may return empty on Android 12+ background restrictions; `phone_wake` wakes but does not unlock a PIN/biometric lock screen.
- Video watch is local-only and video-only (`audio: false`), with no cloud fallback.

## Registry identity

- MCP Registry name: `mcp-name: io.github.ZachDreamZ/phone-harness-rust`

## Research credits

Capability ideas came from [mobile-next/mobile-mcp](https://github.com/mobile-next/mobile-mcp), [CursorTouch/Android-MCP](https://github.com/CursorTouch/Android-MCP), and the original [universal-phone-harness](https://github.com/ZachDreamZ/universal-phone-harness). MCP transport is the official Rust SDK [rmcp](https://github.com/modelcontextprotocol/rust-sdk).

## License

MIT — see [LICENSE](LICENSE).
