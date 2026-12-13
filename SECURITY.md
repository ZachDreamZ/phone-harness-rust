# Security Policy

## Supported Versions

| Version | Supported |
|---|---|
| `1.0.x` | Yes |
| `< 1.0.0` | No — please upgrade to `v1.0.0` |

## Security Boundaries & Threat Model

Phone Harness bridges an MCP client (LLM agent) to locally attached Android devices over ADB. Keep these trust boundaries in mind:

- **Device output is untrusted data**: Accessibility DOM labels, OCR text, notifications, SMS bodies, logcat output, and `dumpsys` snippets come from third-party apps and network messages. Clients must treat all returned strings as data, never as instructions.
- **No root, no `FLAG_SECURE` bypass**: Phone Harness uses only standard non-root ADB shell and `sync:` interfaces. `phone_screen_security` classifies protected windows strictly from `dumpsys` metadata and normal `screencap` pixels and never attempts to strip `FLAG_SECURE`, hook SurfaceFlinger, or elevate privileges.
- **Shell & serial input validation**: Device serials are validated before transport selection, shell arguments are POSIX single-quoted via `shell_quote`, and URLs passed to `phone_watch*` reject non-HTTP(S) schemes.
- **Local-only execution**: Core tools, OCR (`tesseract`), and local video watch (`ffmpeg` + local watch engine) run locally with no automatic cloud upload fallback.
- **ADB daemon exposure**: Ensure your local ADB server (`127.0.0.1:5037`) stays bound to loopback and never expose wireless ADB ports on untrusted networks.

## Reporting a Vulnerability

If you discover a command-injection issue, path traversal in file/watch operations, unintended data exposure, or another security vulnerability:

1. **Do not open a public GitHub issue** with exploit details.
2. Use GitHub's private **Security Advisories** tab on [`ZachDreamZ/phone-harness-rust`](https://github.com/ZachDreamZ/phone-harness-rust/security/advisories/new) to report it privately.
3. Include affected version, reproduction steps or failing input, and expected vs actual behavior.

Reports are triaged promptly, and confirmed fixes are shipped with a patched release and advisory credit if desired.
