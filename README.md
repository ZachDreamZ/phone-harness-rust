<div align="center">

<img src="assets/banner.png" alt="Phone Harness — 89-tool Rust MCP server for real Android devices" width="100%">

<br>

Control real Android devices from an MCP client. This Rust server connects over ADB to inspect screens, interact with apps and verify changes.

[Release v1.0.1](https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.1) · [Architecture](docs/ARCHITECTURE.md) · [89-Tool Reference](docs/TOOLS.md) · [Screen Security](docs/SCREEN_SECURITY.md) · [Changelog](CHANGELOG.md) · [MCP Registry](https://registry.modelcontextprotocol.io/?search=phone-harness-rust)

</div>

## First run

[Installation](#installation) · [Agent loop](#quickstart-agent-loop) · [Benchmarks](#measured-benchmarks)

1. **Set up.** Install the [MCP bundle](https://github.com/ZachDreamZ/phone-harness-rust/releases) in a compatible client, enable USB debugging and approve the computer on your phone. Restart the client.
2. **Try it.** Call `phone_list_devices`, then `phone_health_check`. Once `result.is_connected` is true, call `phone_observe_fast` to inspect the current screen without tapping anything.

---

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/benchmarks-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="assets/benchmarks-light.png">
    <img alt="Measured latency and payload benchmarks comparing Phone Harness v1.0.0 against legacy adb.exe CLI and uiautomator on Huawei JLN-LX1" src="assets/benchmarks-dark.png" width="100%">
  </picture>
</p>

## Highlights

- **Zero-spawn native ADB TCP (`127.0.0.1:5037`)** — speaks the ADB daemon wire protocol directly with a 4-worker persistent `exec:sh -c` pool per serial, parallel shell fan-out (`phone_shell_batch`), structured `shell,v2,raw:` exit-code channels, and native binary `sync:` (`STAT`/`LIST`/`RECV`/`SEND`).
- **26.1x faster UI observation** — parses Android's `dumpsys activity top` View Hierarchy in pure Rust (`275.2 ms` median vs `7,185.9 ms` `uiautomator` on an active animated feed), complete with FNV-1a structural DOM diffing (`diff_only: true`) and automatic `uiautomator` fallback in `mode: "auto"`.
- **Pure-Rust PNG & Set-of-Marks pipeline** — built on `miniz_oxide` alone (zero image-crate bloat): bilinear `max_width` downscaling (**64.5% smaller** vision payloads), rectangular cropping, crisp Set-of-Marks numbered bounding boxes (`include_som: true`), and 16x16 perceptual visual diffing.
- **89 MCP tools across 16 categories** — fused `phone_act_and_observe`, multi-criteria `phone_find_elements`, `phone_tap_ocr`, structured notifications & SMS with automatic OTP/currency extraction, `phone_device_info`, `phone_file_ops`, `phone_port_forward`/`reverse`, `phone_media_control`, trace replay, and app crawl QA.
- **Safety-first & evidence-bound** — generation-gated index taps prevent stale clicks, sleep/lock gates block blind input, and `phone_screen_security` evaluates `dumpsys` metadata before pixels without root or `FLAG_SECURE` bypasses.
- **Single stripped binary** — compiled with Rust 2024 + `rmcp 3.12` + thin LTO, zero Python or Node runtime required for core automation.

---

## Capabilities

<img src="assets/capabilities.png" alt="Phone Harness 89 tools across 16 categories" width="100%">

<details>
<summary><strong>Browse all 16 tool categories (89 tools total — 20 new in v1.0.0)</strong></summary>

| Category | Count | Tools (`v1.0.0` additions in **bold**) |
|---|---:|---|
| Observation & Inspection | 7 | `phone_observe`, **`phone_observe_fast`**, **`phone_find_elements`**, `phone_ocr_screen`, `phone_assert_state`, `phone_health_check`, **`phone_benchmark`** |
| Waiting & Synchronization | 4 | `phone_wait_for`, `phone_wait_for_settle`, `phone_wait_stable`, **`phone_wait_for_change`** |
| Input & Fused Loops | 10 | **`phone_act_and_observe`**, `phone_tap`, **`phone_tap_ocr`**, `phone_double_tap`, `phone_long_press`, `phone_type`, `phone_swipe`, `phone_drag`, `phone_press_key`, **`phone_key_combo`** |
| Navigation & Scrolling | 6 | `phone_open_app`, `phone_open_url`, `phone_open_settings`, `phone_dismiss_dialog`, `phone_scroll_until`, `phone_scroll_collect` |
| Screenshots, SoM & Security | 6 | **`phone_screenshot`**, `phone_save_screenshot`, `phone_take_screenshot`, `phone_start_screen_recording`, `phone_stop_screen_recording`, `phone_screen_security` |
| Local Video Watch | 4 | `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze`, `phone_watch` |
| Apps & Packages | 9 | `phone_list_devices`, `phone_list_apps`, **`phone_list_packages`**, **`phone_app_info`**, `phone_get_foreground_app`, `phone_terminate_app`, `phone_install_app`, `phone_uninstall_app`, `phone_clear_app_data` |
| Notifications | 2 | **`phone_get_notifications`**, **`phone_clear_notifications`** |
| Device, Wireless & Network | 10 | **`phone_device_info`**, `phone_wake`, `phone_pair`, `phone_connect`, `phone_use`, `phone_forget`, **`phone_port_forward`**, **`phone_port_reverse`**, **`phone_broadcast`**, **`phone_media_control`** |
| Clipboard | 2 | `phone_set_clipboard`, `phone_get_clipboard` |
| Location & Orientation | 4 | `phone_set_location`, `phone_clear_location`, `phone_get_orientation`, `phone_set_orientation` |
| Shell, Logs & Settings | 5 | `phone_shell`, **`phone_shell_batch`**, `phone_get_device_logs`, `phone_efficiency_report`, `phone_setting` |
| Data, Files & Permissions | 7 | `phone_get_sms`, `phone_get_call_log`, **`phone_content_query`**, `phone_pull_file`, `phone_push_file`, **`phone_file_ops`**, `phone_grant_permission` |
| Media & Intents | 2 | `phone_record_sound`, `phone_launch_activity` |
| Cloud & Config | 6 | `phone_cloud_status`, `phone_cloud_start`, `phone_cloud_stop`, `phone_config_get`, `phone_config_set`, `phone_update_check` |
| Batch, Trace Replay & Crawl | 5 | `phone_batch`, `phone_start_recording`, `phone_stop_recording`, `phone_replay_trace`, `phone_crawl_app` |

See the complete categorized documentation in [`docs/TOOLS.md`](docs/TOOLS.md).

</details>

---

## Architecture

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/architecture-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="assets/architecture-light.png">
    <img alt="Phone Harness v1.0.0 architecture pipeline from MCP clients through Rust core and native ADB TCP to Android devices" src="assets/architecture-dark.png" width="100%">
  </picture>
</p>

Phone Harness splits cleanly into five focused Rust modules (`src/main.rs`, `src/adb.rs`, `src/xml.rs`, `src/image.rs`, `src/parsers.rs`). Read [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for wire-protocol framing, TTL cache invalidation rules, generation-gated grounding, and pure-Rust PNG internals.

---

## Installation

### Download Prebuilt Release

- **MCPB bundle (one-click)**: download `phone-harness-rust.mcpb` from [GitHub Releases (`v1.0.1`)](https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.1).
- **Windows x86_64 binary**: download `phone_harness_rust-windows-x86_64.exe` and verify against `SHA256SUMS.txt` on the [release page](https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.1).
- **Official MCP Registry**: [`io.github.ZachDreamZ/phone-harness-rust`](https://registry.modelcontextprotocol.io/?search=phone-harness-rust).
- **Cargo** — `cargo install --git https://github.com/ZachDreamZ/phone-harness-rust --tag v1.0.1 --locked`.

### Configure Your MCP Client

<details open>
<summary><strong>OpenCode</strong> (<code>~/.config/opencode/opencode.json</code>)</summary>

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

</details>

<details>
<summary><strong>Claude Code / Claude Desktop</strong> (<code>.mcp.json</code> or <code>claude_desktop_config.json</code>)</summary>

```json
{
  "mcpServers": {
    "phone_harness": {
      "command": "D:\\path\\to\\phone_harness_rust.exe"
    }
  }
}
```

</details>

<details>
<summary><strong>Cursor</strong> (<code>.cursor/mcp.json</code>)</summary>

```json
{
  "mcpServers": {
    "phone_harness": {
      "command": "D:\\path\\to\\phone_harness_rust.exe"
    }
  }
}
```

</details>

<details>
<summary><strong>Codex CLI</strong> (<code>~/.codex/config.toml</code>)</summary>

```toml
[mcp_servers.phone_harness]
command = "D:\\path\\to\\phone_harness_rust.exe"
```

</details>

### Build from Source

Requires Rust `1.89+` (edition `2024`). On Windows MSVC, install Visual Studio C++ Build Tools and the Windows SDK (`kernel32.lib`, `dbghelp.lib`):

```powershell
# Standard Cargo build
cargo build --release

# Or use the included Windows environment helper from a plain shell
powershell -NoProfile -ExecutionPolicy Bypass -File build.ps1
```

### Runtime Prerequisites

- **ADB daemon** running locally on `127.0.0.1:5037` (or `adb` binary on `PATH` / `D:\platform-tools\adb.exe` for automatic bootstrap) and an authorized USB or wireless Android device.
- **Optional — Tesseract OCR** (`PATH` or `PHONE_HARNESS_TESSERACT`) for `phone_ocr_screen`, `phone_tap_ocr`, and `ocr_fallback`.
- **Optional — `ffmpeg`** on `PATH` for MP4 screen recording (`phone_stop_screen_recording`) and local video watch encoding (`phone_watch_stop`).

---

## Quickstart Agent Loop

After restarting the MCP client, call `phone_list_devices` and `phone_health_check`. Version `1.0.1` reports `phone-harness-rust` in the MCP handshake. Check `result.is_connected` before using device metadata. If it is false, follow `result.connection_error` and check the selected serial with `adb devices -l`.

1. **Observe in ~275 ms** — call `phone_observe_fast` (or `phone_observe` with `mode: "auto"`, `diff_only: true`) to get compact indexed elements (`[1]`, `[2]`, …) and an `observation_generation` token.
2. **Act + Observe in one round-trip** — call `phone_act_and_observe` (`action: "tap" | "type" | "swipe" | "key" | "open_app" | ...`) to execute, wait for settle, and receive the updated DOM diff immediately.
3. **Ground visually without blowing tokens** — call `phone_screenshot` with `max_width: 540` and `include_som: true` for a crisp numbered overlay at `418 KB` (`-64.5%` vs raw).
4. **Check protected windows honestly** — call `phone_screen_security` whenever a capture is blank or before recording; see [`docs/SCREEN_SECURITY.md`](docs/SCREEN_SECURITY.md).

### Environment Variables

| Variable | Purpose |
|---|---|
| `PHONE_HARNESS_SERIAL` / `ANDROID_SERIAL` | Pin a specific ADB device serial (otherwise USB is preferred over Wi-Fi) |
| `PHONE_HARNESS_ADB` | Explicit path to `adb` binary for bootstrap / CLI fallback |
| `ADB_SERVER_SOCKET` | Override ADB daemon TCP socket (e.g. `tcp:127.0.0.1:5037`) |
| `ANDROID_ADB_SERVER_PORT` | Override ADB daemon TCP port (default `5037`) |
| `PHONE_HARNESS_HOME` | Override local config and wireless device registry directory |
| `PHONE_HARNESS_TESSERACT` | Explicit path to `tesseract` binary for offline OCR |
| `PHONE_HARNESS_WATCH_SCRIPT` / `PHONE_HARNESS_PYTHON` | Local `--engine local` video analysis script and Python interpreter |
| `PHONE_HARNESS_CLOUD_URL` / `PHONE_HARNESS_CLOUD_KEY` | Optional cloud device lifecycle endpoints (`phone_cloud_*`) |

---

## Measured Benchmarks

All figures below were measured live on the same Windows host connected via USB to a **Huawei JLN-LX1** (`Android 12`, API 31, `arm64-v8a`, `1080×2388 @ 480 dpi`) running an active animated feed (`5` iterations per probe + full 89-tool MCP JSON-RPC stdio sweep):

| Probe | `v1.0.0` (Median) | Same-Host Baseline (Median) | Speedup / Delta |
|---|---:|---:|---:|
| Device discovery (`host:devices-l`) | **0.32 ms** | 20.10 ms (`adb.exe devices -l`) | **62.8x faster** |
| UI observe (`dumpsys activity top`) | **275.2 ms** | 7,185.9 ms (`uiautomator dump`) | **26.1x faster** |
| File stat (`sync:STAT` over TCP) | **16.5 ms** | 78.3 ms (`adb.exe shell stat`) | **4.8x faster** |
| Shell round-trip (`echo ok`) | **26.6 ms** | 63.7 ms (`adb.exe shell echo`) | **2.4x faster** |
| Window-policy screen state | **70.4 ms** | 86.6 ms (`adb.exe shell dumpsys`) | **1.2x faster** |
| Parallel telemetry (`phone_device_info`, 7 probes) | **368 ms** | Serial multi-call | Single MCP round-trip |
| Resized screenshot (`max_width: 540`) | **413.1 KB** PNG | 1,163.5 KB raw PNG | **64.5% smaller** |
| Pure-Rust SoM overlay (`105` boxes, `540px`) | **418 KB** PNG | Unimplemented in `v0.3.0` | Native in-process |
| ADB CLI subprocess fallbacks in 89-tool sweep | **0** (`104` avoided) | 100% spawns | `60.6%` cache hit rate |
| Stripped release binary (`LTO + strip`) | **4.66 MiB** (`4,882,432` B) | ~5.0 MiB (`v0.3.0`, 69 tools) | Smaller with +20 tools |

---

## Known Limitations

- **`FLAG_SECURE` surfaces** (banking/payment apps, DRM video, lock screens) withhold `screencap` pixels; screenshots, SoM, OCR, and video watch cannot inspect them, and `phone_screen_security` reports `SECURE_CONFIRMED` from metadata without attempting any bypass.
- **Custom rendering engines** (Flutter, Unity, Canvas/WebView) may omit Android View text in `dumpsys activity top`; `phone_observe` with `mode: "auto"` automatically falls back to `uiautomator`, or use `phone_ocr_screen` / `phone_tap_ocr`.
- **Android 12+ restrictions**: `phone_get_clipboard` may return empty when triggered from background context; `phone_set_orientation` writes `user_rotation` (some OEM launchers ignore it); `phone_wake` wakes the panel without bypassing PIN/biometric lock screens.
- **Local video watch**: strictly local-only and video-only (`audio: false`), with no cloud fallback.

---

## Visual Assets Pipeline

All repository graphics in [`assets/`](assets/) (`banner.png`, `logo.png`, `benchmarks-{dark,light}.png`, `architecture-{dark,light}.png`, `capabilities.png`) are rendered deterministically to PNG by our zero-dependency **C++20 Direct2D / DirectWrite / WIC** engine in [`tools/assetgen/`](tools/assetgen/README.md) — with strictly zero SVGs and zero AI image generation.

---

## Contributing, Security & License

- **Contributing**: see [`CONTRIBUTING.md`](CONTRIBUTING.md) for formatting, Clippy, unit/mock-TCP test gates, and PR checklist.
- **Security**: see [`SECURITY.md`](SECURITY.md) for vulnerability reporting and device-access threat boundaries.
- **Changelog**: see [`CHANGELOG.md`](CHANGELOG.md) for full release notes.
- **Registry Identity**: `mcp-name: io.github.ZachDreamZ/phone-harness-rust`.
- **Credits**: inspired by [mobile-next/mobile-mcp](https://github.com/mobile-next/mobile-mcp), [CursorTouch/Android-MCP](https://github.com/CursorTouch/Android-MCP), and [universal-phone-harness](https://github.com/ZachDreamZ/universal-phone-harness); MCP transport powered by [modelcontextprotocol/rust-sdk](https://github.com/modelcontextprotocol/rust-sdk) (`rmcp`).
- **License**: [MIT](LICENSE).
