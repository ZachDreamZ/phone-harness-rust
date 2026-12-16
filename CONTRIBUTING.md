# Contributing to Phone Harness

Contributions are welcome — from bug reports and Android OEM parser fixes to new MCP tools and performance improvements.

## Engineering Principles

1. **Zero runtime bloat**: Keep runtime dependencies minimal and strictly in Rust. Do not introduce a Python runtime requirement for core tools.
2. **Backward compatibility**: Existing MCP tool names, parameter names, and `status` / `result` response envelopes must remain compatible across minor versions.
3. **Honest evidence, never fabricated success**: Tools must report measured values or explicit errors (`unsupported`, `stale_generation`, `secure_window`, `SOURCE_INACCESSIBLE`) — never silent empty success.
4. **No `FLAG_SECURE` bypass or root**: All tools operate strictly within standard non-root ADB shell permissions.
5. **Measured performance claims**: Any benchmark numbers added to docs or PRs must come from real runs (`phone_benchmark` or repeatable scripts) with hardware and Android version stated.

## Development Setup

### Prerequisites
- Rust `1.89+` (Edition 2024) with `rustfmt` and `clippy`
- On Windows: Visual Studio C++ Build Tools + Windows 10/11 SDK (`kernel32.lib`, `dbghelp.lib`)
- Android Platform Tools (`adb`) and an authorized USB or wireless Android device for live integration tests

### Local Build & Verification

```powershell
# Format check
cargo fmt --all -- --check

# Lint (warnings are errors)
cargo clippy --all-targets -- -D warnings

# Run all unit and mock-ADB TCP tests
cargo test --all-targets

# Optimized stripped release build (Windows helper sets MSVC/SDK LIB paths)
.\build.ps1
# or directly from a Developer PowerShell:
cargo build --release
```

### Regenerating Visual Assets

All PNG assets in `assets/` are rendered deterministically from C++20 Direct2D/DirectWrite/WIC source in `tools/assetgen/assetgen.cpp` (strictly no SVG files and no AI image generation):

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\tools\assetgen\build.ps1
```

## Module Layout

| File | Responsibility |
|---|---|
| `src/main.rs` | MCP server entrypoint, 89 `#[tool]` handlers, generation lock gate, video watch, screen security, unit & mock-TCP tests |
| `src/adb.rs` | Native ADB daemon TCP client (`:5037`), persistent `exec:sh` pool, `shell,v2`, `sync:`, TTL cache, CLI fallback |
| `src/xml.rs` | `uiautomator` XML parser, fast `dumpsys activity top` view-hierarchy parser, FNV-1a fingerprinting, DOM diffing, element search |
| `src/image.rs` | Pure-Rust PNG decoder/encoder, crop, bilinear `max_width` downscaler, Set-of-Marks (SoM) overlay renderer, perceptual frame diff |
| `src/parsers.rs` | Keycode map, screen/lock state, notifications + OTP/amount extraction, multiline `content query`, fuzzy package resolver, device/app/media parsers |

## Pull Request Checklist

- [ ] `cargo fmt --all -- --check` exits `0`
- [ ] `cargo clippy --all-targets -- -D warnings` exits `0`
- [ ] `cargo test --all-targets` passes with new unit tests covering added parsing or transport logic
- [ ] If tools or parameters changed, update `docs/TOOLS.md`, `README.md`, and `CHANGELOG.md`
- [ ] If verified on a real device, state device model, Android version, and what was tested in the PR description
