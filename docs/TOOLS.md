# Tool Reference (89 Tools)

Phone Harness registers **89 MCP tools** across **16 categories**. All 69 `v0.3.0` tools remain backward compatible; the 20 tools added in `v1.0.0` are marked **New in v1.0.0**.

<img src="../assets/capabilities.png" alt="Phone Harness 89-tool capability map" width="100%">

## Quick Index

| # | Category | Count | Highlights |
|---:|---|---:|---|
| 1 | [Observation & Inspection](#1-observation--inspection-7) | 7 | `phone_observe`, `phone_observe_fast`, `phone_find_elements`, `phone_benchmark` |
| 2 | [Waiting & Synchronization](#2-waiting--synchronization-4) | 4 | `phone_wait_for`, `phone_wait_for_settle`, `phone_wait_for_change` |
| 3 | [Input & Fused Loops](#3-input--fused-loops-10) | 10 | `phone_act_and_observe`, `phone_tap`, `phone_tap_ocr`, `phone_key_combo` |
| 4 | [Navigation & Scrolling](#4-navigation--scrolling-6) | 6 | `phone_open_app`, `phone_scroll_until`, `phone_scroll_collect` |
| 5 | [Screenshots, SoM & Screen Security](#5-screenshots-som--screen-security-6) | 6 | `phone_screenshot`, `phone_save_screenshot`, `phone_screen_security` |
| 6 | [Local Video Watch](#6-local-video-watch-4) | 4 | `phone_watch`, `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze` |
| 7 | [Apps & Packages](#7-apps--packages-9) | 9 | `phone_list_devices`, `phone_list_packages`, `phone_app_info` |
| 8 | [Notifications](#8-notifications-2) | 2 | `phone_get_notifications`, `phone_clear_notifications` |
| 9 | [Device Control, Wireless & Networking](#9-device-control-wireless--networking-10) | 10 | `phone_device_info`, `phone_port_forward`, `phone_broadcast`, `phone_media_control` |
| 10 | [Clipboard](#10-clipboard-2) | 2 | `phone_set_clipboard`, `phone_get_clipboard` |
| 11 | [Location & Orientation](#11-location--orientation-4) | 4 | `phone_set_location`, `phone_get_orientation`, `phone_set_orientation` |
| 12 | [Shell, Logs & System Settings](#12-shell-logs--system-settings-5) | 5 | `phone_shell`, `phone_shell_batch`, `phone_get_device_logs`, `phone_efficiency_report` |
| 13 | [Content Providers, Files & Permissions](#13-content-providers-files--permissions-7) | 7 | `phone_content_query`, `phone_file_ops`, `phone_get_sms`, `phone_pull_file` |
| 14 | [Media & Intents](#14-media--intents-2) | 2 | `phone_record_sound`, `phone_launch_activity` |
| 15 | [Cloud & Config](#15-cloud--config-6) | 6 | `phone_config_get`, `phone_config_set`, `phone_cloud_status` |
| 16 | [Batching, Trace Replay & Crawl QA](#16-batching-trace-replay--crawl-qa-5) | 5 | `phone_batch`, `phone_replay_trace`, `phone_crawl_app` |

---

## 1. Observation & Inspection (7)

| Tool | Since | Description |
|---|:-:|---|
| `phone_observe` | v0.3 | Observe the current phone screen and return a compact indexed DOM (`mode`: `auto`, `fast`, `full`, `ocr`; optional `diff_only`, `filter_interactive_only`, `include_resource_ids`, `ocr_fallback`) |
| `phone_observe_fast` | **v1.0** | Ultra-fast (~275 ms median) UI observation via Android View Hierarchy (`dumpsys activity top`) with automatic `uiautomator` fallback and optional `diff_only` |
| `phone_find_elements` | **v1.0** | Query cached or freshly observed UI elements by `text`, `exact_text`, `desc`, `resource_id`, `class`, `regex`, `clickable`, `editable`, `scrollable`, or `enabled` |
| `phone_ocr_screen` | v0.3 | OCR a screen with local Tesseract and return word-level bounding boxes (offline fallback when accessibility text is empty) |
| `phone_assert_state` | v0.3 | Deterministically verify text and foreground-package assertions against the live UI tree |
| `phone_health_check` | v0.3 | Check the selected device against a fresh ADB listing and a read-only query. A successful diagnostic with `is_connected: false` includes `connection_error` and omits unavailable hardware metadata. |
| `phone_benchmark` | **v1.0** | Run live non-destructive latency benchmarks across native ADB TCP, persistent shell, View Hierarchy, screencap, and optional `uiautomator` |

## 2. Waiting & Synchronization (4)

| Tool | Since | Description |
|---|:-:|---|
| `phone_wait_for` | v0.3 | Poll locally until text, `resource_id`, or foreground app conditions pass or time out |
| `phone_wait_for_settle` | v0.3 | Wait until screen content stops changing using fast View Hierarchy fingerprint, `uiautomator`, or pure-Rust visual pixel diff (`method: "visual"`) |
| `phone_wait_stable` | v0.3 | Wait for the observed DOM to remain identical for a bounded number of consecutive polls |
| `phone_wait_for_change` | **v1.0** | Wait until the screen changes from its current baseline using View Hierarchy fingerprint, `uiautomator`, or pure-Rust visual pixel diff |

## 3. Input & Fused Loops (10)

All touch/text/chord inputs check the sleep/lock screen gate before executing.

| Tool | Since | Description |
|---|:-:|---|
| `phone_act_and_observe` | **v1.0** | Execute an action (`tap`, `double_tap`, `long_press`, `type`, `swipe`, `drag`, `key`, `key_combo`, `open_app`, `open_url`, `back`, `home`, `delay`), settle, and return the fresh observation + optional resized/SoM screenshot in one MCP round-trip |
| `phone_tap` | v0.3 | Tap an element by `index` (generation-gated), `text`, `resource_id`, or `(x, y)` coordinates |
| `phone_tap_ocr` | **v1.0** | Locate text on screen via local Tesseract OCR (substring or regex) and tap its center coordinates (supports `dry_run`) |
| `phone_double_tap` | v0.3 | Double-tap an element by `index`, `text`, `resource_id`, or coordinates |
| `phone_long_press` | v0.3 | Long-press an element by `index`, `text`, `resource_id`, or coordinates |
| `phone_type` | v0.3 | Type text into the focused field or an `index`, `text`, or `resource_id` target |
| `phone_swipe` | v0.3 | Swipe directionally (`up`, `down`, `left`, `right`) or between explicit start/end coordinates |
| `phone_drag` | v0.3 | Drag continuously from one screen coordinate to another |
| `phone_press_key` | v0.3 | Press any of 45+ named Android keys (`HOME`, `BACK`, `ENTER`, `VOLUME_UP`, `MEDIA_PLAY_PAUSE`, `APP_SWITCH`, …) or raw numeric keycode (`0..=350`) |
| `phone_key_combo` | **v1.0** | Send a simultaneous multi-key chord via `input keycombination` (e.g. `["CTRL_LEFT", "A"]`) |

## 4. Navigation & Scrolling (6)

| Tool | Since | Description |
|---|:-:|---|
| `phone_open_app` | v0.3 | Launch an Android app by package ID or friendly alias/fuzzy name (e.g. `"chrome"`, `"settings"`, `"whatsapp"`) |
| `phone_open_url` | v0.3 | Open an `http://` or `https://` URL in the default browser |
| `phone_open_settings` | v0.3 | Jump directly to a named Android settings section (`wifi`, `bluetooth`, `display`, `apps`, `developer`, …) |
| `phone_dismiss_dialog` | v0.3 | Detect and respond (`allow`, `deny`, `dismiss`) to system permission or alert dialogs |
| `phone_scroll_until` | v0.3 | Scroll in bounded steps until target text or app conditions appear |
| `phone_scroll_collect` | v0.3 | Collect visible text across bounded scrolls until a stop condition or end-of-list is reached |

## 5. Screenshots, SoM & Screen Security (6)

| Tool | Since | Description |
|---|:-:|---|
| `phone_screenshot` | **v1.0** | Capture a screenshot as an MCP image content block with optional pure-Rust `max_width` downscaling, rectangular `crop`, and Set-of-Marks (`include_som`) numbered overlay |
| `phone_save_screenshot` | v0.3 | Save a screenshot to a local path with optional pure-Rust SoM overlay, `crop`, and `max_width` resize |
| `phone_take_screenshot` | v0.3 | Capture and return the raw full-resolution screen as a PNG MCP image block |
| `phone_start_screen_recording` | v0.3 | Start local frame-capture screen recording |
| `phone_stop_screen_recording` | v0.3 | Stop screen recording and encode captured frames to MP4 (requires `ffmpeg` on `PATH`) |
| `phone_screen_security` | v0.3 | Evidence-bound screen classifier (`SECURE_CONFIRMED`, `PROTECTED_CONTENT_INDICATED`, `SOURCE_INACCESSIBLE`, `BLACK_UNCLASSIFIED`, `BLACK_CONTENT_LIKELY`, `CONTENT_VISIBLE`) — see [`SCREEN_SECURITY.md`](SCREEN_SECURITY.md) |

## 6. Local Video Watch (4)

| Tool | Since | Description |
|---|:-:|---|
| `phone_watch_start` | v0.3 | Open a video source on the device and begin bounded local frame capture (`fps` 1–4, `max_seconds` 1–120, `audio: false`) |
| `phone_watch_stop` | v0.3 | Stop a watch session and encode captured frames into a local video-only MP4 (refuses `FLAG_SECURE` windows cleanly) |
| `phone_watch_analyze` | v0.3 | Analyze a captured local MP4 with the local watch script (`--engine local`; never uses cloud engines) |
| `phone_watch` | v0.3 | One-call capture + local encode + frame-grounded question answering |

## 7. Apps & Packages (9)

| Tool | Since | Description |
|---|:-:|---|
| `phone_list_devices` | v0.3 | List current ADB devices and states. The selected serial may be absent or offline. An empty list means ADB reported no devices. If both the TCP query and `adb devices -l` fail, the tool returns an error. |
| `phone_list_apps` | v0.3 | List installed third-party packages (TTL-cached) |
| `phone_list_packages` | **v1.0** | Search cached installed packages (third-party or system+user) with substring or regex filtering |
| `phone_app_info` | **v1.0** | Inspect version, UID, running PIDs, launcher activity, APK path, and granted permissions by package or alias |
| `phone_get_foreground_app` | v0.3 | Return the currently foreground Android package name |
| `phone_terminate_app` | v0.3 | Force-stop an app (`am force-stop`) |
| `phone_install_app` | v0.3 | Install a local APK onto the device |
| `phone_uninstall_app` | v0.3 | Uninstall an app by package name and invalidate package cache |
| `phone_clear_app_data` | v0.3 | Wipe app storage and cache (`pm clear`) |

## 8. Notifications (2)

| Tool | Since | Description |
|---|:-:|---|
| `phone_get_notifications` | **v1.0** | Read active notifications with structured package/title/body, clearable/ongoing flags, and automatic OTP code & currency amount extraction |
| `phone_clear_notifications` | **v1.0** | Dismiss all clearable notifications or cancel one specific notification by key |

## 9. Device Control, Wireless & Networking (10)

| Tool | Since | Description |
|---|:-:|---|
| `phone_device_info` | **v1.0** | Parallel 7-probe device telemetry (model, Android/API version, battery, RAM, `/data` storage, Wi-Fi IP/SSID, display geometry, uptime, foreground app) |
| `phone_wake` | v0.3 | Wake display (`keyevent 224`) and report awake/lock status |
| `phone_pair` | v0.3 | Pair a wireless Android 11+ debugging device via mDNS service name or `host:port` + pairing code |
| `phone_connect` | v0.3 | Connect to a paired wireless endpoint and record it in the local device registry |
| `phone_use` | v0.3 | Select the active primary device serial for subsequent calls |
| `phone_forget` | v0.3 | Remove a device from the local registry and clear primary selection |
| `phone_port_forward` | **v1.0** | Add, list, or remove host→device ADB TCP port forwards natively over TCP |
| `phone_port_reverse` | **v1.0** | Add, list, or remove device→host ADB reverse TCP port forwards natively over TCP |
| `phone_broadcast` | **v1.0** | Send an Android broadcast intent (`am broadcast`) with optional component, data URI, and typed extras |
| `phone_media_control` | **v1.0** | Inspect active media sessions or control playback and audio stream volume (`status`, `play`, `pause`, `play_pause`, `next`, `previous`, `stop`, `mute`, `volume_up`, `volume_down`, `set_volume`) |

## 10. Clipboard (2)

| Tool | Since | Description |
|---|:-:|---|
| `phone_set_clipboard` | v0.3 | Write text to the device clipboard for fast Unicode pasting |
| `phone_get_clipboard` | v0.3 | Read text from the device clipboard (subject to Android 12+ background restrictions) |

## 11. Location & Orientation (4)

| Tool | Since | Description |
|---|:-:|---|
| `phone_set_location` | v0.3 | Override GPS coordinates via mock test provider (`oc-mock`) with optional accuracy |
| `phone_clear_location` | v0.3 | Remove the mocked GPS location provider |
| `phone_get_orientation` | v0.3 | Read current display rotation (`user_rotation` + `mCurrentRotation`) |
| `phone_set_orientation` | v0.3 | Switch device orientation (`portrait` or `landscape`) and invalidate cached screen geometry |

## 12. Shell, Logs & System Settings (5)

| Tool | Since | Description |
|---|:-:|---|
| `phone_shell` | v0.3 | Execute an ADB shell command over the persistent TCP pool (or `shell,v2,raw:` when `timeout_ms` is specified) |
| `phone_shell_batch` | **v1.0** | Execute up to 32 shell commands in parallel (default) or sequentially over pooled persistent TCP workers |
| `phone_get_device_logs` | v0.3 | Read `logcat` with optional buffer, priority level, package PID resolution, Rust-side text filter, and `clear` flag |
| `phone_efficiency_report` | v0.3 | Report session step count, latency percentiles, transport counters (`tcp` hits, persistent hits, CLI fallbacks, cache hit rate) |
| `phone_setting` | v0.3 | Read or write an Android system setting (`settings get` / `settings put` across `system`, `secure`, `global`) |

## 13. Content Providers, Files & Permissions (7)

| Tool | Since | Description |
|---|:-:|---|
| `phone_get_sms` | v0.3 | Read recent SMS inbox messages newest-first with multiline-safe body parsing and OTP/currency extraction |
| `phone_get_call_log` | v0.3 | Read recent call log entries newest-first with duration and call type decoding |
| `phone_content_query` | **v1.0** | Query any Android `ContentProvider` URI (SMS, call log, contacts, media, settings) with multiline-safe structured row parsing |
| `phone_pull_file` | v0.3 | Pull a file from the device to a local path (native ADB `sync:RECV` with CLI fallback) |
| `phone_push_file` | v0.3 | Push a local file to the device (native ADB `sync:SEND` with CLI fallback) |
| `phone_file_ops` | **v1.0** | Native ADB `sync:` & device file operations: `stat`, `list`, `exists`, `read_text`, `write_text`, `mkdir`, `rm`, `mv`, `cp` |
| `phone_grant_permission` | v0.3 | Grant a runtime Android permission to an app package (`pm grant`) |

## 14. Media & Intents (2)

| Tool | Since | Description |
|---|:-:|---|
| `phone_record_sound` | v0.3 | Trigger device sound recorder microphone capture using media key events |
| `phone_launch_activity` | v0.3 | Launch an Android activity by intent action, data URI, or explicit component |

## 15. Cloud & Config (6)

| Tool | Since | Description |
|---|:-:|---|
| `phone_cloud_status` | v0.3 | Check cloud device lifecycle configuration (`PHONE_HARNESS_CLOUD_URL` + `PHONE_HARNESS_CLOUD_KEY`) |
| `phone_cloud_start` | v0.3 | Request cloud device startup (requires configured cloud backend) |
| `phone_cloud_stop` | v0.3 | Request cloud device shutdown (requires configured cloud backend) |
| `phone_config_get` | v0.3 | Read local Phone Harness JSON config and active version |
| `phone_config_set` | v0.3 | Set one local config key (`platform`, `adb`, or `serial`) |
| `phone_update_check` | v0.3 | Offline version check using the compiled `CARGO_PKG_VERSION` constant (makes no network calls) |

## 16. Batching, Trace Replay & Crawl QA (5)

| Tool | Since | Description |
|---|:-:|---|
| `phone_batch` | v0.3 | Execute an ordered sequence of mixed phone actions (`tap`, `double_tap`, `long_press`, `press_key`, `key_combo`, `swipe`, `drag`, `type`, `open_app`, `open_url`, `open_settings`, `back`, `home`, `wake`, `shell`, `set_clipboard`, `wait_for`, `wait_settle`, `delay`, `observe`) in one MCP call |
| `phone_start_recording` | v0.3 | Begin recording interaction actions into a JSONL trace file |
| `phone_stop_recording` | v0.3 | Flush and close the recorded JSONL trace |
| `phone_replay_trace` | v0.3 | Deterministically replay a recorded JSONL interaction trace |
| `phone_crawl_app` | v0.3 | Explore an app's screen graph using structural FNV-1a fingerprinting and emit a QA audit report |
