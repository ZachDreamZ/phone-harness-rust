# C++20 Direct2D Asset Generator (`tools/assetgen`)

Every visual asset in [`assets/`](../../assets/) is rendered deterministically to PNG by [`assetgen.cpp`](assetgen.cpp) using native Windows **C++20**, **Direct2D**, **DirectWrite**, and **Windows Imaging Component (WIC)**.

- **Zero external libraries** — links only Windows SDK system libraries (`d2d1.lib`, `dwrite.lib`, `windowscodecs.lib`, `ole32.lib`) with a self-contained RAII `ComPtr<T>`.
- **Zero SVG and zero AI image generation** — all geometry, typography, gradients, rounded capsules, rounded-cap arcs, clipped squircles, and Bezier flow arrows are procedurally drawn in C++20 directly onto RGBA8 WIC bitmaps and encoded as crisp PNGs.
- **Measured data only** — every latency and payload figure rendered in `benchmarks-{dark,light}.png` and `banner.png` comes from real measurements taken against a live Android device (`Huawei JLN-LX1`, Android 12, USB) and `adb.exe` on the same host.

## Generated Assets

| Output File | Resolution | Theme | Purpose |
|---|---:|---|---|
| `assets/logo.png` | `512 × 512` | Transparent | Square app emblem with clipped squircle, signal arcs, and Set-of-Marks phone mark |
| `assets/banner.png` | `2400 × 800` | Dark | Top repository hero banner with live phone SoM mockup, KPI strip, and terminal trace |
| `assets/benchmarks-dark.png` | `1800 × 920` | Dark | Measured latency & payload comparison (`v1.0.0` vs `adb.exe` / `uiautomator`) |
| `assets/benchmarks-light.png` | `1800 × 920` | Light | Light-mode counterpart paired via `<picture>` in `README.md` |
| `assets/architecture-dark.png` | `1800 × 840` | Dark | 4-stage pipeline diagram (MCP Clients → Rust Core → Native ADB TCP → Android Device) |
| `assets/architecture-light.png` | `1800 × 840` | Light | Light-mode counterpart paired via `<picture>` in `README.md` |
| `assets/capabilities.png` | `1800 × 780` | Dark | 6-card overview of all 89 MCP tools across 16 categories |

## Regenerating Assets (Windows)

Requires Visual Studio C++ Build Tools (`cl.exe` with C++20 support) and the Windows 10/11 SDK.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools/assetgen/build.ps1
```

Optional: pass `-OutDir <path>` to render into an alternate directory without touching `assets/`.

## Build Flags

`build.ps1` compiles with strict warnings and UTF-8 source interpretation:

```text
cl.exe /nologo /utf-8 /std:c++20 /EHsc /O2 /W4 tools/assetgen/assetgen.cpp
  /link d2d1.lib dwrite.lib windowscodecs.lib ole32.lib
```
