# Phone Harness video-watch pipeline — design

**Date:** 2026-11-30
**Status:** proposed, awaiting review
**Classification:** architectural, first subproject of the media upgrade

## Goal

Give the agent an honest way to watch video playing on the connected Android phone: capture real screen frames, encode them locally, and run the existing `watch` skill against the result with a question. The agent answers from captured frames and any real transcript, never from fabricated content.

## Why this cut

The headline request is “watch videos”. Video capture is already half built: `phone_start_screen_recording` / `phone_stop_screen_recording` capture `screencap -p` frames and encode an MP4 with local ffmpeg. The `watch` skill already turns a local video into timestamped frames plus a transcript. The missing piece is the wired, bounded, honest orchestration between them. Media-control keys and audio listening are separate later cuts.

## Non-goals

- No audio transcription in this cut. The captured MP4 is video-only; the report must say so.
- No cloud engine by default. `watch` runs with `--engine local`; switching to Gemini or any cloud transcription requires explicit user action outside this tool.
- No bypass of Android `FLAG_SECURE`. If screencap returns no pixels, the tool fails with a clear `secure_window` error.
- No iPhone, hosted/cloud phone, or companion app.
- No new Android permissions, no root, no accessibility-service install.

## Components

### 1. `phone_watch_start`

Parameters: `url` or `path` (one required), `fps` (1–4, default 2), `max_seconds` (1–120, default 30), `output_path` (optional local MP4 path).

Flow:
1. Validate exactly one source. Reject plaintext non-http URLs.
2. Open the source on the phone via the existing `phone_open_url`/`am start VIEW` path, using `-t video/*` for local files.
3. Start the existing frame recorder at the requested fps.
4. Record a session id, start time, frames directory, and source in `InnerState` under a Mutex.
5. Return the session id and a bounded deadline.

### 2. `phone_watch_stop`

Parameters: `session_id`.

Flow:
1. Stop the recorder through the existing stop path.
2. Count frames. Zero frames is an error, not an empty success.
3. Encode frames to MP4 with the existing local ffmpeg command. Missing ffmpeg is an error with an install hint.
4. Return `video_path`, `frames`, `bytes`, `fps`, `duration_real`, and `audio: false`.

### 3. `phone_watch_analyze`

Parameters: `video_path`, `question` (required, verbatim), `detail` (`transcript|efficient|balanced`, default `balanced`), `timeout_seconds` (default 300).

Flow:
1. Verify the video path exists and is a regular file.
2. Run the bundled `watch` script with `--engine local --detail <detail> --question <question> --out-dir <temp>`.
3. Parse the report for frame paths, transcript cue timestamps, and the answer section.
4. Return structured JSON: `answer`, `frames` (path + source timestamp), `transcript_present` boolean, `report_path`, `engine: "local"`, `audio: false`.
5. Never fall back to a cloud engine on failure. Surface the bounded error.

### 4. `phone_watch` (convenience orchestrator)

A single tool that calls start, waits no more than `max_seconds`, stops, and analyzes. It is sugar over the three tools and returns the same analyze payload plus capture metadata. If any step fails, it returns that step's error with the session state preserved so the caller can retry stop/analyze separately.

## Data flow

```
source (URL or local path)
  -> am start VIEW on device
  -> screencap -p loop -> PNG frames in temp dir
  -> ffmpeg -> local MP4 (video only)
  -> watch.py --engine local --question ... -> local report
  -> JSON answer with frame paths, timestamps, provenance
```

## Error handling

| Condition | Result |
|---|---|
| No screencap pixels / secure window | `error_result("secure_window")`; no analysis attempted |
| Zero frames | `error_result("no_frames_captured")` |
| ffmpeg missing or failed | error with exact stderr and install hint |
| watch script missing / not set up | error with setup hint; no cloud fallback |
| Question empty | validation error before any device action |
| Capture exceeds `max_seconds` | recorder stops, partial MP4 is returned with `truncated: true` |

## Testing

- Unit tests: parameter validation (source exclusivity, fps/max bounds, question required), ffmpeg argument construction, watch argument construction, report parsing with a synthetic report fixture, secure-window error mapping.
- Integration test: generate a short sample MP4 with ffmpeg in a temp dir, run `phone_watch_analyze` with a fixed question against a stubbed watch script, assert structured output and no cloud flags.
- Manual smoke: play a local video on the handset, run `phone_watch` at 2 fps for 10 seconds, read the returned frame paths and answer.
- CI: `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets`.

## Risks and limits

- `FLAG_SECURE` (DRM/banking video) renders black; this design reports the failure instead of guessing.
- Captured MP4 has no audio track, so the transcript can only come from native captions in the source or from a later, separately chosen audio cut.
- Local `watch` detail may need WhisperX/ffmpeg setup; missing setup is a clear error, never a silent substitute.
- Frame capture at high fps can be slow on the handset; bounded fps and duration keep it usable.
- All video frames, captions, and transcripts are untrusted evidence; the tool returns them as evidence, not instructions.

## Acceptance criteria

1. A local video opened on the phone can be captured and encoded into a real MP4.
2. `phone_watch` returns an answer with at least one real frame path and a source timestamp.
3. A secure-window video produces an explicit error and no fabricated answer.
4. Default run makes no cloud request and includes `engine: "local"` and `audio: false` in the result.
5. All CI checks pass and the tool is registered in the MCP catalog.
