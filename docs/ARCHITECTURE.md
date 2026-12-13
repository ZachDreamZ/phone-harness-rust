# Architecture

Phone Harness is a single-binary **Rust 2024** MCP server built on [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) (`3.12.0`). It eliminates per-command `adb.exe` process spawning by speaking the native ADB daemon TCP protocol directly, pooling persistent shell workers per device, parsing Android UI trees in pure Rust, and running all image processing (`PNG`, downscaling, cropping, Set-of-Marks, perceptual diff) in-process with zero external runtime dependencies.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../assets/architecture-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../assets/architecture-light.png">
  <img alt="Phone Harness v1.0.0 architecture pipeline" src="../assets/architecture-dark.png" width="100%">
</picture>

## Module Layout

| File | Lines | Responsibility |
|---|---:|---|
| [`src/main.rs`](../src/main.rs) | 10,878 | `rmcp` stdio server, 89 `#[tool]` handlers, `InnerState` lifecycle, generation-gated grounding, screen-state gating, local video watch, and screen security classifier |
| [`src/adb.rs`](../src/adb.rs) | 1,238 | Native ADB daemon TCP client (`127.0.0.1:5037`), 4-worker persistent `exec:sh -c` pool per serial, parallel `shell_parallel`, `shell,v2,raw:` exit-code channel, native `sync:` (`STAT`/`LIST`/`RECV`/`SEND`), port forward/reverse, TTL caches, and `CREATE_NO_WINDOW` |
| [`src/parsers.rs`](../src/parsers.rs) | 863 | 45+ Android keycodes & chord mappings, multiline-safe `content query` parser, structured notification parser with OTP/amount extraction, fuzzy app-alias/package resolver, parallel `device_info`, `app_info`, `media_sessions`, and fast `dumpsys window policy` screen state |
| [`src/xml.rs`](../src/xml.rs) | 742 | Single-pass zero-regex `uiautomator` XML parser, zero-alloc XML entity unescaper, fast `dumpsys activity top` View Hierarchy parser with absolute bounds accumulation, FNV-1a DOM fingerprinting, compact DOM diffing, and multi-criteria element finder |
| [`src/image.rs`](../src/image.rs) | 573 | Pure-Rust 8-bit PNG decoder and encoder (`miniz_oxide`), box/bilinear `max_width` downscaler, rectangular cropper, Set-of-Marks (SoM) bounding boxes + 5x7 numbered pill badges, and 16x16 block perceptual `frame_diff_score` |

---

## Native ADB TCP Transport (`src/adb.rs`)

Legacy Android MCP servers invoke `adb.exe` as a fresh child process on every tool call. On Windows, spawning `adb.exe` + connecting to the daemon + tearing down handles costs ~20–85 ms per call even before the Android device starts work.

Phone Harness communicates directly with the local ADB daemon over TCP (`127.0.0.1:5037`, overridable via `ADB_SERVER_SOCKET=tcp:host:port` or `ANDROID_ADB_SERVER_PORT`):

1. **Host queries** — `host:devices-l`, `host-serial:<serial>:forward`, and `reverse:` run directly over short-lived TCP sockets (`0.32 ms` median for `host:devices-l` on Huawei JLN-LX1 vs `20.10 ms` spawning `adb.exe`).
2. **Persistent `exec:sh -c` Worker Pool** — Each device serial maintains up to `MAX_WORKERS_PER_SERIAL = 4` persistent shell connections. Each command is framed with a monotonic `SENTINEL_SEQ` marker so stdout and exit code return without process spawn overhead (`26.63 ms` median round-trip vs `63.72 ms` via `adb.exe shell`).
3. **Parallel Fan-Out (`shell_parallel`)** — Multi-probe operations like `phone_device_info` (7 telemetry probes) and `phone_shell_batch` (up to 32 commands) dispatch across pooled workers concurrently (`368 ms` total for 7 probes in one MCP round-trip).
4. **Structured `shell,v2,raw:` Channel** — Used when an explicit timeout or separated stdout/stderr/exit-code framing is required (`phone_shell` with `timeout_ms`).
5. **Native `sync:` Protocol** — `STAT`, `LIST`, `RECV`, and `SEND` (64 KiB chunk size) run binary ADB sync packets directly (`16.48 ms` median `sync:STAT` vs `78.33 ms` via `adb.exe shell stat`), eliminating shell escaping bugs on spaces, quotes, and UTF-8 paths.
6. **Automatic CLI Fallback** — If the ADB daemon is stopped or unreachable, `adb.rs` transparently falls back to the resolved `adb` executable spawned with `CREATE_NO_WINDOW` (`0x0800_0000`) on Windows so MCP clients never flash terminal windows.

### Per-Device TTL Metadata Caches

| Cache | Default TTL | Invalidated On |
|---|---:|---|
| `host:devices-l` snapshot | `450 ms` | Explicit `phone_list_devices` fresh query, connect/forget |
| Screen awake / lock state | `2,000 ms` | `phone_wake`, power keyevent, or shell error |
| Display dimensions & density | `30 s` | `phone_set_orientation` |
| Installed package list | `15 s` | `phone_install_app`, `phone_uninstall_app` |

---

## Fast Observation & Generation-Gated Grounding (`src/xml.rs`)

Android's `uiautomator dump` blocks waiting for UI idle states and commonly takes 2–8 seconds on animated feeds (measured **7,185.9 ms** median on a live animated feed on Huawei JLN-LX1).

Phone Harness supports four observation modes in `phone_observe`:

- **`fast` (also `phone_observe_fast`)** — Parses `dumpsys activity top` View Hierarchy output directly in Rust, accumulating parent-to-child coordinate offsets into absolute screen bounds (**275.2 ms** median, **26.1x faster** than `uiautomator` on the same live screen).
- **`auto`** — Runs the fast View Hierarchy path first and automatically falls back to `uiautomator` if interactive labels are empty (e.g., Flutter, Unity, or WebView canvases).
- **`full` / `uiautomator`** — Full accessibility XML dump with bounded retry on `"could not get idle state"` (`DUMP_MAX_ATTEMPTS = 4`, `250 ms` delay).
- **`ocr`** — Captures a screenshot and extracts word-level bounding boxes via local Tesseract OCR.

### Generation Counter & DOM Diffing

Every observation increments `InnerState::generation` (an `AtomicU64`) and snapshots the indexed element table (`[1]`, `[2]`, …) alongside an **FNV-1a** structural DOM fingerprint:

- Index-based actions (`phone_tap`, `phone_type`, `phone_long_press`, `phone_double_tap` with `index`) verify `observation_generation` to prevent acting on stale UI snapshots after a navigation or modal transition.
- Text, `resource_id`, OCR, and explicit `(x, y)` selectors bypass generation checks.
- Passing `diff_only: true` returns only added, removed, or changed elements compared to `prev_elements`, slashing LLM context tokens on repeated loops.
- `phone_act_and_observe` fuses action + settle wait + fresh observation + optional Set-of-Marks PNG into a single MCP round-trip.

---

## Pure-Rust Image & Set-of-Marks Pipeline (`src/image.rs`)

Built directly on `miniz_oxide` with zero `image`/`png` crate bloat:

- **8-bit PNG Decoder & Encoder** — Supports grayscale, RGB, indexed palette, grayscale+alpha, and RGBA inputs; encodes fast Sub-filtered zlib deflate (level 2) PNGs.
- **Bilinear / Box Downscaler (`max_width`)** — Resizing a 1080×2388 screencap to `max_width: 540` cuts PNG size from **1,163.5 KB** down to **413.1 KB** (**64.5% smaller** base64 vision payload).
- **Crop & Set-of-Marks (`include_som: true`)** — Renders crisp color-coded bounding boxes and bitmap 5×7 numbered pill badges onto the RGBA buffer in-process (`105` elements annotated cleanly into a `418 KB` PNG).
- **Perceptual Frame Diff** — Computes 16×16 block Mean Absolute Difference (MAD) and changed-block ratio to power `method: "visual"` in `phone_wait_for_settle` and `phone_wait_for_change`.

---

## Safety Gates & Deterministic Boundaries

- **Sleep / Lock Input Gate** — Before mutating input (`tap`, `type`, `swipe`, `drag`, `long_press`, `double_tap`, `key_combo`, `tap_ocr`), `gate_input` checks cached `dumpsys window policy` / `power` state and refuses input with an explicit `call phone_wake first` error if the device is asleep or locked.
- **Evidence-Bound Screen Security** — See [`SCREEN_SECURITY.md`](SCREEN_SECURITY.md) for the `phone_screen_security` metadata-first classifier and `FLAG_SECURE` refusal behavior in `phone_watch`.
- **Environment Variable Surface** — All configuration overrides are explicit and minimal:
  - `PHONE_HARNESS_SERIAL` / `ANDROID_SERIAL` — pin a target serial
  - `PHONE_HARNESS_ADB` — explicit ADB binary path override
  - `ADB_SERVER_SOCKET` / `ANDROID_ADB_SERVER_PORT` — ADB daemon TCP endpoint override (default `127.0.0.1:5037`)
  - `PHONE_HARNESS_HOME` — override local config/registry home directory
  - `PHONE_HARNESS_TESSERACT` — explicit Tesseract binary path for OCR tools
  - `PHONE_HARNESS_WATCH_SCRIPT` / `PHONE_HARNESS_PYTHON` — local `--engine local` video analysis script and Python path
  - `PHONE_HARNESS_CLOUD_URL` / `PHONE_HARNESS_CLOUD_KEY` — optional cloud device lifecycle integration
