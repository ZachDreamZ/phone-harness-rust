# Changelog

All notable changes to `phone-harness-rust` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.1] - 2026-12-16

### Fixed
- `phone_health_check` now verifies a fresh ADB listing and a read-only device query. Disconnected devices return `is_connected: false` and a `connection_error` without placeholder hardware data.
- `phone_list_devices` distinguishes a successful empty listing from a failed native query and CLI fallback.
- MCP initialization now identifies `phone-harness-rust` and reports the package version. All 89 tool names and input schemas are unchanged.
- The Windows MCP bundle resolves its executable relative to the installation folder, including paths with spaces.
- Non-Windows builds pass strict Clippy while Windows subprocesses retain `CREATE_NO_WINDOW`.

### Changed
- Documented the Rust 1.89 minimum required by the existing locked dependencies and updated the source installation command to use the release tag.

## [1.0.0] - 2026-12-13

### Added
- **Native ADB Daemon TCP Engine (`src/adb.rs`)**: Direct `127.0.0.1:5037` protocol client with a 4-worker persistent `exec:sh -c` pool per serial, parallel shell execution (`shell_parallel`), `shell,v2,raw:` exit-code channel, native `sync:STAT`/`LIST`/`RECV`/`SEND` transfers, port forwarding/reversing, per-device TTL metadata caches, and `CREATE_NO_WINDOW` on Windows.
- **Fast View-Hierarchy Observation & DOM Diffing (`src/xml.rs`)**: `dumpsys activity top` view-hierarchy parser with absolute coordinate accumulation, FNV-1a DOM fingerprints, `diff_only` structural deltas, multi-criteria element search, and automatic `uiautomator` fallback in `mode: "auto"`.
- **Pure-Rust PNG & Set-of-Marks Pipeline (`src/image.rs`)**: Zero-extra-dependency PNG decode/encode, bilinear `max_width` downscaling, rectangular cropping, numbered Set-of-Marks (SoM) bounding boxes (`include_som: true`), and 32x32 perceptual `frame_diff_score` powering visual settle/change detection.
- **Upgraded Parsers & Smart App Resolution (`src/parsers.rs`)**: 45+ Android keycodes (modifiers, media, navigation), multiline-safe `content query` parser, structured notification parser with OTP and currency amount extraction, fuzzy app alias/package resolution, parallel `device_info`, `app_info`, and `media_sessions`.
- **20 New MCP Tools (69 -> 89 total)**:
  - `phone_act_and_observe`, `phone_observe_fast`, `phone_find_elements`, `phone_wait_for_change`, `phone_benchmark`
  - `phone_tap_ocr`, `phone_key_combo`, `phone_screenshot`
  - `phone_get_notifications`, `phone_clear_notifications`, `phone_content_query`
  - `phone_device_info`, `phone_app_info`, `phone_list_packages`
  - `phone_port_forward`, `phone_port_reverse`, `phone_broadcast`, `phone_media_control`
  - `phone_shell_batch`, `phone_file_ops`
- **C++20 Visual Asset Pipeline (`tools/assetgen/`)**: Deterministic Direct2D/DirectWrite/WIC PNG generator replacing SVG/HTML assets with dark and light raster assets.
- **Repository & Documentation Suite**: `docs/ARCHITECTURE.md`, `docs/TOOLS.md`, `docs/SCREEN_SECURITY.md`, `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`, and GitHub issue/PR templates.

### Changed
- Upgraded `Cargo.toml` release profile (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`), producing a smaller `4.66 MiB` binary with 89 tools.
- Replaced `adb.exe` subprocess spawning on the hot path with native ADB TCP (`0.32 ms` median `host:devices-l`, `26.6 ms` median persistent shell, `275.2 ms` median fast view-hierarchy observe on Huawei JLN-LX1, `0` CLI fallbacks).
- Upgraded `phone_save_screenshot` with working `include_som`, `max_width`, and `crop` support; upgraded `phone_wait_for_settle` with `method: "visual"` pixel diff support.
- Updated `server.json` and `.mcpb` bundle manifest to `1.0.0`.

### Fixed
- Multiline SMS and call log bodies in `phone_get_sms` / `phone_get_call_log` via stateful `content query` row parsing.
- `phone_stop_screen_recording` preserving active `phone_watch` frame directories until `phone_watch_stop` finishes encoding.
- Aspect-ratio preservation in `resize_max_width` for narrow cropped regions.

## [0.3.0] - 2026-11-30

### Added
- **Evidence-bound Screen Security Classifier**: `phone_screen_security` evaluating `dumpsys` activity/window/SurfaceFlinger metadata first and PNG pixel statistics second across six explicit states (`SECURE_CONFIRMED`, `PROTECTED_CONTENT_INDICATED`, `SOURCE_INACCESSIBLE`, `BLACK_UNCLASSIFIED`, `BLACK_CONTENT_LIKELY`, `CONTENT_VISIBLE`), with emulator fixture test harness under `tools/secure-fixture/`.
- **Local Video Watch Pipeline**: `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze`, and `phone_watch` for bounded local MP4 frame capture and local analysis.
- **OCR & Semantic Helpers**: `phone_ocr_screen`, opt-in `ocr_fallback` on `phone_observe`, wireless lifecycle (`phone_pair`, `phone_connect`, `phone_use`, `phone_forget`), semantic scrolling (`phone_scroll_until`, `phone_scroll_collect`), and `phone_wait_stable`.
- **Official MCP Registry Metadata**: `server.json` and prebuilt `.mcpb` bundle distribution.

[1.0.1]: https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.1
[1.0.0]: https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v1.0.0
[0.3.0]: https://github.com/ZachDreamZ/phone-harness-rust/releases/tag/v0.3.0
