# Screen Security & Local Video Watch

Phone Harness includes an evidence-bound foreground screen classifier (`phone_screen_security`) and a local-only, video-only capture pipeline (`phone_watch`, `phone_watch_start`, `phone_watch_stop`, `phone_watch_analyze`). Neither feature attempts root access or `FLAG_SECURE` bypasses.

## Evidence Hierarchy (`phone_screen_security`)

`phone_screen_security` inspects Android system metadata **first** and PNG pixel statistics **only as corroboration**:

1. `dumpsys activity activities` — resolves foreground component (`mResumedActivity` / top resumed activity).
2. `dumpsys window windows` — correlates the foreground window and parses `fl=` window flags (both symbolic `SECURE` and hex bitmask `0x00002000`, ignoring private flags) into a three-valued `TriState` (`true`, `false`, `unknown`).
3. `dumpsys SurfaceFlinger` — inspects protected/secure composition layers referencing the foreground package (`isSecure=true` / protected buffers) into a `TriState`.
4. Live `screencap` or saved frame PNG statistics — checks whether capture returned usable pixels (`source_invalid`), uniform black frames (`frames_black`), inter-frame changes (`frames_change`), and visible UI controls (`controls_visible`).

### Classification Table

Exact priority order implemented in `classify_security` (`src/main.rs`):

| Priority | Classification | Condition | Meaning |
|---:|---|---|---|
| 1 | `SECURE_CONFIRMED` | `window_secure == True` | Foreground window explicitly sets `WindowManager.LayoutParams.FLAG_SECURE` (`0x00002000`). |
| 2 | `PROTECTED_CONTENT_INDICATED` | `surface_protected == True` | A secure/protected SurfaceFlinger layer references the foreground package (e.g., DRM video surface). |
| 3 | `SOURCE_INACCESSIBLE` | `source_invalid == true` | Capture returned 0 bytes or unreadable pixel data without confirmed `FLAG_SECURE` metadata. |
| 4 | `BLACK_CONTENT_LIKELY` | `frames_black && window_secure == False && (frames_change \|\| controls_visible)` | Pixels are black, but the window is explicitly non-secure and UI controls or frame changes are present (e.g., dark fade / intentional black screen). |
| 5 | `BLACK_UNCLASSIFIED` | `frames_black` (metadata missing or inconclusive) | All pixels are black, and metadata cannot prove or disprove `FLAG_SECURE`. |
| 6 | `CONTENT_VISIBLE` | Otherwise | At least one analyzed frame contains non-black pixel content. |

### Epistemic Guarantees

- **A black PNG alone never proves `FLAG_SECURE`.** Without confirming metadata, black frames classify as `BLACK_UNCLASSIFIED` (or `BLACK_CONTENT_LIKELY` when non-secure metadata plus UI/change corroborates it).
- **Missing metadata is always `unknown`, never `false`.**
- **0-byte capture with confirmed `FLAG_SECURE` still reports `SECURE_CONFIRMED`** rather than a generic capture error.
- **No bypasses.** Phone Harness never roots, patches, or circumvents protected surfaces.

---

## Emulator Fixture Evidence (`tools/secure-fixture`)

The repository includes a standalone two-activity Android fixture app in [`tools/secure-fixture/`](../tools/secure-fixture/README.md) (`com.bench.securefixture`):

- `NormalActivity` — renders an animated 32-band color pattern (`PatternView`) without `FLAG_SECURE`.
- `SecureActivity` — renders the exact same `PatternView` with `WindowManager.LayoutParams.FLAG_SECURE`.

Verified against `emulator-5554` (AVD `mira_phone`, API 30, `x86_64`):

- `normal.png` captures a real 1080×1920 animated frame (`fl=` without `SECURE`, `isSecure=false`).
- `secure.png` returns `0` bytes from `screencap` on API 30 while `dumpsys` confirms `fl=... SECURE ...` and `isSecure=true`.

---

## Local Video Watch Boundaries (`phone_watch*`)

- **Local-only**: analysis runs strictly via a local script supporting `--engine local` (`PHONE_HARNESS_WATCH_SCRIPT`, optional `PHONE_HARNESS_PYTHON`). No cloud fallback exists.
- **Video-only**: captures bounded frames (`fps` 1–4, `max_seconds` 1–120, `audio: false`) and encodes them locally with `ffmpeg`.
- **`FLAG_SECURE` refusal**: `phone_watch_stop` and `phone_watch` run `phone_screen_security` and abort cleanly with the structured `SECURE_CONFIRMED` security payload when a protected window is active.
