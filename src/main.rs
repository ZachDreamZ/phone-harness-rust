mod adb;
mod image;
mod parsers;
mod xml;

use crate::adb::{AdbClient, CachedProps, DeviceLookup, ShellOutput, adb_bin, new_command};
use crate::parsers::key_code;
#[cfg(test)]
use crate::xml::unescape_xml;
use crate::xml::{
    Element, ElementQuery, compact_dom, compact_dom_with_options, diff_dom, dom_fingerprint,
    find_elements, parse_nodes, parse_view_hierarchy,
};
use base64::Engine;
use regex::Regex;
use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use rmcp::transport::stdio;
use rmcp::{ServiceExt, tool, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct InnerState {
    serial: Mutex<String>,
    generation: AtomicU64,
    elements: Mutex<Vec<Element>>,
    prev_elements: Mutex<Vec<Element>>,
    action_count: AtomicU64,
    latencies: Mutex<Vec<u64>>,
    recording_path: Mutex<Option<String>>,
    trace_steps: Mutex<Vec<Value>>,
    screen_stop: Mutex<Option<Arc<AtomicBool>>>,
    screen_dir: Mutex<Option<String>>,
    screen_fps: Mutex<f64>,
    screen_output: Mutex<Option<String>>,
    screen_handle: Mutex<Option<JoinHandle<()>>>,
    screen_attempts: Arc<AtomicU64>,
    watch_sessions: Mutex<HashMap<String, WatchSession>>,
    watch_seq: AtomicU64,
    adb_client: Arc<AdbClient>,
}

#[derive(Clone)]
struct PhoneHarness {
    inner: Arc<InnerState>,
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn bounds_center(bounds: (i32, i32, i32, i32)) -> (i32, i32) {
    ((bounds.0 + bounds.2) / 2, (bounds.1 + bounds.3) / 2)
}

/// Input gate decision derived from `dumpsys power` and `dumpsys window` text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenState {
    awake: bool,
    locked: bool,
}

impl ScreenState {
    fn blocked_reason(self) -> Option<&'static str> {
        if !self.awake {
            Some("screen is asleep; call phone_wake first")
        } else if self.locked {
            Some("screen is locked; call phone_wake first")
        } else {
            None
        }
    }
}

fn parse_bool_flag(text: &str, key: &str) -> Option<bool> {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix('=')
            .or_else(|| rest.strip_prefix(':'))
            .unwrap_or(rest)
            .trim_start();
        if rest.starts_with("true") {
            return Some(true);
        }
        if rest.starts_with("false") {
            return Some(false);
        }
    }
    None
}

const DUMP_XML_PATH: &str = "/data/local/tmp/oc_dump.xml";
const DUMP_MAX_ATTEMPTS: u32 = 4;
const DUMP_RETRY_DELAY_MS: u64 = 250;
const DUMP_DETAIL_LIMIT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DumpFailure {
    Idle,
    EmptyXml,
    Other,
}

impl DumpFailure {
    fn retryable(self) -> bool {
        matches!(self, DumpFailure::Idle | DumpFailure::EmptyXml)
    }
}

fn has_idle_state_error(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    lowered.contains("could not get idle state") || lowered.contains("couldn't get idle state")
}

fn is_usable_dump_xml(xml: &str) -> bool {
    let trimmed = xml.trim();
    !trimmed.is_empty() && trimmed.contains("<hierarchy")
}

fn classify_dump_attempt(dump: Result<&str, &str>, xml: &str) -> Option<DumpFailure> {
    let output = match dump {
        Ok(text) | Err(text) => text,
    };
    if has_idle_state_error(output) {
        return Some(DumpFailure::Idle);
    }
    if dump.is_err() {
        return Some(DumpFailure::Other);
    }
    if !is_usable_dump_xml(xml) {
        return Some(DumpFailure::EmptyXml);
    }
    None
}

fn parse_wakefulness(text: &str) -> Option<bool> {
    const KEY: &str = "mWakefulness=";
    for line in text.lines() {
        let Some(rest) = line.find(KEY).map(|idx| &line[idx + KEY.len()..]) else {
            continue;
        };
        match rest.split_whitespace().next().unwrap_or("") {
            "Awake" => return Some(true),
            "Asleep" | "Dozing" => return Some(false),
            _ => continue,
        }
    }
    None
}

fn focus_is_locked(window: &str) -> bool {
    for line in window.lines() {
        if !(line.contains("mCurrentFocus")
            || line.contains("mFocusedWindow")
            || line.contains("mFocusedApp"))
        {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("keyguard")
            || lower.contains("lockscreen")
            || lower.contains("notification_shade")
        {
            return true;
        }
    }
    false
}

fn parse_screen_state(power: &str, window: &str) -> ScreenState {
    // Power is authoritative for sleep; window is the fallback and keyguard source.
    let awake = parse_wakefulness(power)
        .or_else(|| parse_bool_flag(window, "mAwake"))
        .unwrap_or(true);
    let locked = parse_bool_flag(window, "mKeyguardShowing")
        .or_else(|| parse_bool_flag(window, "keyguardShowing"))
        .unwrap_or(false)
        || focus_is_locked(window);
    ScreenState { awake, locked }
}

fn should_retry_dump(failure: DumpFailure, attempt: u32) -> bool {
    failure.retryable() && attempt < DUMP_MAX_ATTEMPTS
}

fn dump_failure_reason(failure: DumpFailure) -> &'static str {
    match failure {
        DumpFailure::Idle => "UI did not reach idle state ('could not get idle state')",
        DumpFailure::EmptyXml => "empty or stale hierarchy XML",
        DumpFailure::Other => "adb shell command failed",
    }
}

fn dump_error_message(failure: DumpFailure, attempts: u32, detail: &str) -> String {
    let detail = detail.trim();
    let mut message = format!(
        "{} after {} attempt(s) at {}",
        dump_failure_reason(failure),
        attempts,
        DUMP_XML_PATH
    );
    if !detail.is_empty() {
        let short: String = detail.chars().take(DUMP_DETAIL_LIMIT).collect();
        let truncated = short.chars().count() < detail.chars().count();
        let suffix = if truncated { "…" } else { "" };
        message.push_str(&format!(" (last output: {}{})", short, suffix));
    }
    message
}

impl PhoneHarness {
    fn new() -> Self {
        let adb_client = Arc::new(AdbClient::new());
        let serial = Self::detect_serial_with(&adb_client);
        Self {
            inner: Arc::new(InnerState {
                serial: Mutex::new(serial),
                generation: AtomicU64::new(0),
                elements: Mutex::new(Vec::new()),
                prev_elements: Mutex::new(Vec::new()),
                action_count: AtomicU64::new(0),
                latencies: Mutex::new(Vec::new()),
                recording_path: Mutex::new(None),
                trace_steps: Mutex::new(Vec::new()),
                screen_stop: Mutex::new(None),
                screen_dir: Mutex::new(None),
                screen_fps: Mutex::new(4.0),
                screen_output: Mutex::new(None),
                screen_handle: Mutex::new(None),
                screen_attempts: Arc::new(AtomicU64::new(0)),
                watch_sessions: Mutex::new(HashMap::new()),
                watch_seq: AtomicU64::new(0),
                adb_client,
            }),
        }
    }

    fn current_serial(&self) -> String {
        if let Some(pin) = serial_pin() {
            return pin;
        }
        self.inner
            .serial
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }

    fn set_serial(&self, serial: &str) {
        let clean = serial.trim().to_string();
        if let Ok(mut value) = self.inner.serial.lock() {
            if *value != clean && !value.is_empty() {
                self.inner.adb_client.invalidate_device(&value);
            }
            *value = clean;
        }
    }

    fn resolve_serial(&self) -> Result<String, String> {
        self.resolve_serial_with(DeviceLookup::AllowCached)
    }

    fn resolve_serial_with(&self, lookup: DeviceLookup) -> Result<String, String> {
        let pin = serial_pin();
        let (preferred, pinned) = match pin {
            Some(p) => (p, true),
            None => (self.current_serial(), false),
        };
        let resolved = self
            .inner
            .adb_client
            .resolve_online_serial(&preferred, pinned, lookup)?;
        if !pinned && resolved != preferred {
            self.set_serial(&resolved);
        }
        Ok(resolved)
    }

    fn shell_raw(&self, command: &str) -> Result<ShellOutput, String> {
        let serial = self.resolve_serial()?;
        self.inner
            .adb_client
            .shell_fast(&serial, command, Duration::from_secs(20))
    }

    fn shell_v2_raw(&self, command: &str, timeout: Duration) -> Result<ShellOutput, String> {
        let serial = self.resolve_serial()?;
        self.inner.adb_client.shell_v2(&serial, command, timeout)
    }

    fn shell_parallel(
        &self,
        commands: &[&str],
        timeout: Duration,
    ) -> Result<Vec<Result<ShellOutput, String>>, String> {
        let serial = self.resolve_serial()?;
        Ok(self
            .inner
            .adb_client
            .shell_parallel(&serial, commands, timeout))
    }

    fn adb_bytes(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        if args.first() == Some(&"exec-out") && args.len() >= 2 {
            let serial = self.resolve_serial()?;
            let command = args[1..].join(" ");
            return self
                .inner
                .adb_client
                .exec_bytes(&serial, &command, Duration::from_secs(20));
        }
        self.inner
            .adb_client
            .stats
            .cli_fallbacks
            .fetch_add(1, Ordering::Relaxed);
        let mut cmd = new_command(&adb_bin());
        let serial = self
            .resolve_serial()
            .unwrap_or_else(|_| self.current_serial());
        if !serial.is_empty() {
            cmd.arg("-s").arg(&serial);
        }
        cmd.args(args);
        let out = cmd
            .output()
            .map_err(|e| format!("adb spawn failed: {}", e))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(out.stdout)
    }

    fn adb_file(&self, args: &[&str]) -> Result<String, String> {
        if args.len() == 3 && args[0] == "pull" {
            let (remote, local) = (args[1], args[2]);
            if let Ok(serial) = self.resolve_serial()
                && let Ok(stat) =
                    self.inner
                        .adb_client
                        .sync_stat(&serial, remote, Duration::from_secs(10))
                && stat.is_file()
                && let Ok(bytes) =
                    self.inner
                        .adb_client
                        .sync_pull_bytes(&serial, remote, Duration::from_secs(60))
            {
                let local_path = PathBuf::from(local);
                let target_path = if local_path.is_dir() {
                    let fname = remote.rsplit('/').next().unwrap_or("pulled_file");
                    local_path.join(fname)
                } else {
                    if let Some(parent) = local_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    local_path
                };
                std::fs::write(&target_path, &bytes)
                    .map_err(|e| format!("write pulled file failed: {}", e))?;
                return Ok(format!(
                    "{}: 1 file pulled ({} bytes via native ADB sync)",
                    remote,
                    bytes.len()
                ));
            }
        } else if args.len() == 3 && args[0] == "push" {
            let (local, remote) = (args[1], args[2]);
            let local_path = PathBuf::from(local);
            if local_path.is_file()
                && let Ok(bytes) = std::fs::read(&local_path)
                && let Ok(serial) = self.resolve_serial()
            {
                let dest = if self
                    .inner
                    .adb_client
                    .sync_stat(&serial, remote, Duration::from_secs(5))
                    .map(|s| s.is_dir())
                    .unwrap_or(false)
                {
                    let fname = local_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("pushed_file");
                    format!("{}/{}", remote.trim_end_matches('/'), fname)
                } else {
                    remote.to_string()
                };
                if let Ok(sent) = self.inner.adb_client.sync_push_bytes(
                    &serial,
                    &dest,
                    &bytes,
                    0o100644,
                    Duration::from_secs(60),
                ) {
                    return Ok(format!(
                        "{}: 1 file pushed ({} bytes via native ADB sync)",
                        local, sent
                    ));
                }
            }
        }

        self.inner
            .adb_client
            .stats
            .cli_fallbacks
            .fetch_add(1, Ordering::Relaxed);
        let mut cmd = new_command(&adb_bin());
        let serial = self
            .resolve_serial()
            .unwrap_or_else(|_| self.current_serial());
        if !serial.is_empty() {
            cmd.arg("-s").arg(&serial);
        }
        cmd.args(args);
        let out = cmd
            .output()
            .map_err(|e| format!("adb spawn failed: {}", e))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
            return Err(if stderr.is_empty() { stdout } else { stderr });
        }
        Ok(stdout)
    }

    fn record_action(&self, action: &str, latency_ms: u64) {
        self.record_action_detail(action, latency_ms, json!({}));
    }

    fn record_action_detail(&self, action: &str, latency_ms: u64, meta: Value) {
        self.inner.action_count.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut times) = self.inner.latencies.lock() {
            times.push(latency_ms);
        }
        if let Ok(path) = self.inner.recording_path.lock()
            && path.is_some()
            && let Ok(mut steps) = self.inner.trace_steps.lock()
        {
            let mut entry = json!({
                "action": action,
                "latency_ms": latency_ms,
                "generation": self.inner.generation.load(Ordering::SeqCst)
            });
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), meta.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            steps.push(entry);
        }
    }

    fn detect_serial_with(client: &AdbClient) -> String {
        if let Ok(devices) = client.list_devices_fresh() {
            if let Some(pin) = serial_pin() {
                if devices
                    .iter()
                    .any(|d| d.serial == pin && d.state == "device")
                {
                    return pin;
                }
                return pin;
            }
            let online: Vec<_> = devices.iter().filter(|d| d.state == "device").collect();
            if online.len() == 1 {
                return online[0].serial.clone();
            }
            if online.len() > 1 {
                let usb: Vec<_> = online.iter().filter(|d| d.is_usb).collect();
                if usb.len() == 1 {
                    return usb[0].serial.clone();
                }
                return online[0].serial.clone();
            }
            return String::new();
        }
        Self::detect_serial()
    }

    fn detect_serial() -> String {
        let output = new_command(&adb_bin()).arg("devices").arg("-l").output();
        let Ok(out) = output else {
            return String::new();
        };
        let text = String::from_utf8_lossy(&out.stdout).to_string();

        // An explicit pin always wins, so a second device cannot steal the session.
        for key in ["PHONE_HARNESS_SERIAL", "ANDROID_SERIAL"] {
            if let Ok(want) = std::env::var(key) {
                let want = want.trim();
                if want.is_empty() {
                    continue;
                }
                for line in text.lines().skip(1) {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 && parts[0] == want && parts[1] == "device" {
                        return want.to_string();
                    }
                }
            }
        }

        let mut ready: Vec<(&str, bool)> = Vec::new();
        for line in text.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 && parts[1] == "device" {
                // USB serials have no colon; network adb ids are host:port.
                ready.push((parts[0], !parts[0].contains(':') || line.contains("usb:")));
            }
        }
        if ready.len() == 1 {
            return ready[0].0.to_string();
        }
        if ready.len() > 1 {
            // Prefer the single USB phone when a Wi-Fi device is also attached.
            let usb: Vec<&str> = ready
                .iter()
                .filter(|(_, is_usb)| *is_usb)
                .map(|(serial, _)| *serial)
                .collect();
            if usb.len() == 1 {
                return usb[0].to_string();
            }
            // Deterministic fallback; pin explicitly with PHONE_HARNESS_SERIAL.
            return ready[0].0.to_string();
        }
        String::new()
    }

    #[allow(dead_code)]
    fn adb(&self, args: &[&str]) -> Result<String, String> {
        self.inner
            .adb_client
            .stats
            .cli_fallbacks
            .fetch_add(1, Ordering::Relaxed);
        let mut cmd = new_command(&adb_bin());
        let serial = self
            .resolve_serial()
            .unwrap_or_else(|_| self.current_serial());
        if !serial.is_empty() {
            cmd.arg("-s").arg(&serial);
        }
        cmd.args(args);
        let out = cmd
            .output()
            .map_err(|e| format!("adb spawn failed: {}", e))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                format!("adb command failed: {:?}", args)
            } else {
                err
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    fn shell(&self, command: &str) -> Result<String, String> {
        let out = self.shell_raw(command)?;
        if out.exit_code == 0 {
            Ok(out.combined_trimmed())
        } else {
            let msg = out.combined_trimmed();
            Err(if msg.is_empty() {
                format!("shell command exited with code {}", out.exit_code)
            } else {
                msg
            })
        }
    }

    fn dump_xml(&self) -> Result<String, String> {
        const SPLIT: &str = "__PH_XML_SPLIT__";
        // Single round-trip per attempt: remove stale XML first, dump with --compressed
        // (falling back cleanly on older builds), then cat the freshly written hierarchy.
        let cmd = format!(
            "rm -f {p}; __o=$(uiautomator dump --compressed {p} 2>&1); __r=$?; case \"$__o\" in *\"Unknown option\"*|*\"usage:\"*) __o=$(uiautomator dump {p} 2>&1); __r=$?;; esac; printf '%s\\n{s}\\n' \"$__o\"; [ -s {p} ] && cat {p}; exit $__r",
            p = DUMP_XML_PATH,
            s = SPLIT
        );
        let mut last_failure = DumpFailure::Other;
        let mut last_detail = String::new();
        for attempt in 1..=DUMP_MAX_ATTEMPTS {
            let res = self.shell_raw(&cmd);
            let (dump_ok, dump_msg, xml) = match res {
                Ok(out) => {
                    let combined = out.combined_trimmed();
                    if let Some((head, tail)) = combined.split_once(SPLIT) {
                        (
                            out.exit_code == 0,
                            head.trim().to_string(),
                            tail.trim().to_string(),
                        )
                    } else {
                        (out.exit_code == 0, combined, String::new())
                    }
                }
                Err(e) => (false, e, String::new()),
            };
            last_detail = dump_msg.clone();
            let dump_ref = if dump_ok {
                Ok(dump_msg.as_str())
            } else {
                Err(dump_msg.as_str())
            };
            match classify_dump_attempt(dump_ref, &xml) {
                None => return Ok(xml),
                Some(failure) => {
                    last_failure = failure;
                    if !should_retry_dump(failure, attempt) {
                        return Err(dump_error_message(failure, attempt, &last_detail));
                    }
                }
            }
            thread::sleep(Duration::from_millis(DUMP_RETRY_DELAY_MS));
        }
        Err(dump_error_message(
            last_failure,
            DUMP_MAX_ATTEMPTS,
            &last_detail,
        ))
    }

    fn observe_fast_nodes(&self) -> Result<(String, Vec<Element>), String> {
        let out = self.shell_raw("dumpsys activity top")?;
        if out.exit_code != 0 && out.stdout.trim().is_empty() {
            return Err(format!(
                "dumpsys activity top failed (exit {}): {}",
                out.exit_code,
                out.combined_trimmed()
            ));
        }
        Ok(parse_view_hierarchy(&out.stdout))
    }

    fn commit_elements(&self, nodes: Vec<Element>) -> (u64, Vec<Element>) {
        let prev = {
            let mut slot = self.inner.elements.lock().unwrap();
            std::mem::replace(&mut *slot, nodes)
        };
        if let Ok(mut prev_slot) = self.inner.prev_elements.lock() {
            *prev_slot = prev.clone();
        }
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        (generation, prev)
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_core(
        &self,
        mode: &str,
        filter_interactive_only: bool,
        include_resource_ids: bool,
        diff_only: bool,
        include_raw_image: bool,
        include_som_image: bool,
        max_width: Option<u32>,
        ocr_fallback: bool,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let mode_norm = mode.trim().to_ascii_lowercase();
        let actual_mode;
        let mut fg_from_top = String::new();
        let keyboard_visible;

        let nodes = match mode_norm.as_str() {
            "fast" => {
                actual_mode = "fast";
                let batch = self.shell_parallel(
                    &[
                        "dumpsys activity top",
                        "dumpsys input_method | grep -m1 mInputShown",
                    ],
                    Duration::from_secs(10),
                )?;
                let top_text = batch
                    .first()
                    .and_then(|r| r.as_ref().ok())
                    .map(|o| o.stdout.as_str())
                    .unwrap_or("");
                if top_text.trim().is_empty() {
                    return Err("dumpsys activity top returned empty output".to_string());
                }
                let im_text = batch
                    .get(1)
                    .and_then(|r| r.as_ref().ok())
                    .map(|o| o.stdout.as_str())
                    .unwrap_or("");
                keyboard_visible = parsers::parse_keyboard_visible(im_text);
                let (pkg, els) = parse_view_hierarchy(top_text);
                fg_from_top = pkg;
                els
            }
            "auto" => {
                let batch = self.shell_parallel(
                    &[
                        "dumpsys activity top",
                        "dumpsys input_method | grep -m1 mInputShown",
                    ],
                    Duration::from_secs(10),
                )?;
                let im_text = batch
                    .get(1)
                    .and_then(|r| r.as_ref().ok())
                    .map(|o| o.stdout.as_str())
                    .unwrap_or("");
                keyboard_visible = parsers::parse_keyboard_visible(im_text);
                let fast_res = batch
                    .first()
                    .and_then(|r| r.as_ref().ok())
                    .map(|o| parse_view_hierarchy(&o.stdout));
                match fast_res {
                    Some((pkg, els)) if !els.is_empty() => {
                        actual_mode = "fast";
                        fg_from_top = pkg;
                        els
                    }
                    _ => {
                        actual_mode = "uiautomator";
                        let xml = self
                            .dump_xml()
                            .map_err(|e| format!("uiautomator dump failed: {}", e))?;
                        parse_nodes(&xml)
                    }
                }
            }
            _ => {
                actual_mode = "uiautomator";
                let xml = self
                    .dump_xml()
                    .map_err(|e| format!("uiautomator dump failed: {}", e))?;
                let im = self
                    .shell_raw("dumpsys input_method | grep -m1 mInputShown")
                    .map(|o| o.stdout)
                    .unwrap_or_default();
                keyboard_visible = parsers::parse_keyboard_visible(&im);
                parse_nodes(&xml)
            }
        };

        let (generation_number, prev_nodes) = self.commit_elements(nodes.clone());
        let fp = format!("{:016x}", dom_fingerprint(&nodes));
        let diff_val = if diff_only {
            Some(diff_dom(&prev_nodes, &nodes, filter_interactive_only))
        } else {
            None
        };
        let dom = if diff_only
            && diff_val
                .as_ref()
                .and_then(|d| d.get("changed").and_then(Value::as_bool))
                == Some(false)
        {
            String::new()
        } else {
            compact_dom_with_options(&nodes, filter_interactive_only, include_resource_ids)
        };

        let foreground_app = if !fg_from_top.is_empty() {
            fg_from_top
        } else {
            self.foreground_package()
        };
        let (sw, sh) = self.screen_size();

        let accessibility_text_empty = !nodes
            .iter()
            .any(|node| !node.text.trim().is_empty() || !node.desc.trim().is_empty());
        let ocr = if ocr_fallback && accessibility_text_empty {
            match self.ocr_capture_and_read(None, 20) {
                Ok((image_path, boxes)) => json!({
                    "attempted": true,
                    "used": true,
                    "reason": "accessibility text empty",
                    "image_path": image_path,
                    "text_boxes": ocr_boxes_to_json(&boxes),
                    "count": boxes.len()
                }),
                Err(e) => {
                    let mut payload = e.to_json();
                    payload["attempted"] = json!(true);
                    payload["used"] = json!(false);
                    payload
                }
            }
        } else {
            json!({"attempted": false, "used": false})
        };

        let mut payload = json!({
            "foreground_app": foreground_app,
            "screen_size": format!("{}x{}", sw, sh),
            "keyboard_visible": keyboard_visible,
            "element_count": nodes.len(),
            "compact_dom": dom,
            "observation_generation": generation_number,
            "mode": actual_mode,
            "fingerprint": fp,
            "latency_ms": started.elapsed().as_millis() as u64,
            "image_requested": include_raw_image || include_som_image,
            "ocr_fallback": ocr
        });

        if let Some(d) = diff_val {
            payload["diff"] = d;
        }

        if include_raw_image || include_som_image {
            let som_slice = if include_som_image {
                Some(nodes.as_slice())
            } else {
                None
            };
            match self
                .adb_bytes(&["exec-out", "screencap", "-p"])
                .and_then(|raw| {
                    if raw.len() < 100 {
                        Err("screencap returned no image data".to_string())
                    } else {
                        image::process_screenshot_png(&raw, som_slice, None, max_width)
                    }
                }) {
                Ok((png_bytes, iw, ih, som_drawn)) => {
                    payload["image_mime"] = json!("image/png");
                    payload["image_width"] = json!(iw);
                    payload["image_height"] = json!(ih);
                    payload["image_bytes"] = json!(png_bytes.len());
                    payload["som_annotated"] = json!(include_som_image);
                    payload["som_boxes"] = json!(som_drawn);
                    payload["image_base64"] =
                        json!(base64::prelude::BASE64_STANDARD.encode(&png_bytes));
                }
                Err(e) => {
                    payload["image_error"] = json!(e);
                }
            }
        }

        Ok(payload)
    }

    async fn observe_fields(&self) -> Result<Observation, String> {
        self.observe_fields_mode(false).await
    }

    async fn observe_fields_mode(&self, fast_mode: bool) -> Result<Observation, String> {
        let mode = if fast_mode { "auto" } else { "uiautomator" };
        let value = self.observe_core(mode, false, false, false, false, false, None, false)?;
        Ok(Observation {
            dom: value["compact_dom"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            package: value["foreground_app"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        })
    }

    async fn swipe_for_scroll(
        &self,
        direction: &str,
        distance: Option<String>,
        duration_ms: i32,
    ) -> Result<(), String> {
        let raw = self
            .phone_swipe(Parameters(SwipeParams {
                direction: Some(direction.to_string()),
                distance,
                start_x: None,
                start_y: None,
                end_x: None,
                end_y: None,
                duration_ms,
            }))
            .await;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("swipe response parse failed: {}", e))?;
        if value.get("status").and_then(Value::as_str) != Some("success") {
            return Err(value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("swipe failed")
                .to_string());
        }
        Ok(())
    }

    fn parse_nodes(xml: &str) -> Vec<Element> {
        parse_nodes(xml)
    }

    #[allow(dead_code)]
    fn compact_dom(nodes: &[Element], interactive_only: bool) -> String {
        compact_dom(nodes, interactive_only)
    }

    fn foreground_package(&self) -> String {
        static FG_RE: OnceLock<Regex> = OnceLock::new();
        let re = FG_RE.get_or_init(|| Regex::new(r"u0\s+([^\s/]+)/").unwrap());
        if let Ok(out) = self.shell_raw("dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'") {
            if let Some(cap) = re.captures(&out.stdout) {
                return cap[1].to_string();
            }
            if let Some(fg) = parse_foreground_activity(&out.stdout) {
                return fg.package;
            }
        }
        String::new()
    }

    fn screen_state(&self) -> ScreenState {
        let serial = self.resolve_serial().unwrap_or_default();
        if !serial.is_empty()
            && let Some((awake, locked)) = self.inner.adb_client.get_cached_screen_state(&serial)
        {
            return ScreenState { awake, locked };
        }
        // Fast path: `dumpsys window policy` (~76ms vs ~500ms power+window).
        if let Ok(out) = self.shell_raw("dumpsys window policy")
            && let Some((awake, locked)) = parsers::parse_window_policy_state(&out.stdout)
        {
            if !serial.is_empty() {
                self.inner
                    .adb_client
                    .put_cached_screen_state(&serial, awake, locked);
            }
            return ScreenState { awake, locked };
        }
        // Fallback: parallel `dumpsys power` + `dumpsys window`.
        let (power, window) = match self.shell_parallel(
            &["dumpsys power", "dumpsys window"],
            Duration::from_secs(10),
        ) {
            Ok(mut results) => {
                let w = results
                    .pop()
                    .and_then(|r| r.ok())
                    .map(|o| o.stdout)
                    .unwrap_or_default();
                let p = results
                    .pop()
                    .and_then(|r| r.ok())
                    .map(|o| o.stdout)
                    .unwrap_or_default();
                (p, w)
            }
            Err(_) => (String::new(), String::new()),
        };
        let state = parse_screen_state(&power, &window);
        if !serial.is_empty() {
            self.inner
                .adb_client
                .put_cached_screen_state(&serial, state.awake, state.locked);
        }
        state
    }

    fn gate_input(&self, action: &str) -> Result<(), String> {
        match self.screen_state().blocked_reason() {
            Some(reason) => Err(format!("{} blocked: {}", action, reason)),
            None => Ok(()),
        }
    }

    fn screen_metrics(&self) -> (i32, i32, i32) {
        let serial = self.resolve_serial().unwrap_or_default();
        if !serial.is_empty()
            && let Some(cached) = self.inner.adb_client.get_cached_display(&serial)
        {
            return cached;
        }
        static SIZE_RE: OnceLock<Regex> = OnceLock::new();
        static DENS_RE: OnceLock<Regex> = OnceLock::new();
        let size_re = SIZE_RE.get_or_init(|| Regex::new(r"(\d+)x(\d+)").unwrap());
        let dens_re = DENS_RE.get_or_init(|| Regex::new(r"density:\s*(\d+)").unwrap());

        let text = self.shell("wm size; wm density").unwrap_or_default();
        // Prefer "Override size:" if present, otherwise first WxH match.
        let (mut w, mut h) = (1080, 2388);
        for line in text.lines() {
            if let Some(cap) = size_re.captures(line) {
                let cw = cap[1].parse::<i32>().unwrap_or(1080);
                let ch = cap[2].parse::<i32>().unwrap_or(2388);
                w = cw;
                h = ch;
                if line.to_ascii_lowercase().contains("override") {
                    break;
                }
            }
        }
        let mut density = 0i32;
        for line in text.lines() {
            if let Some(cap) = dens_re.captures(line) {
                density = cap[1].parse::<i32>().unwrap_or(0);
                if line.to_ascii_lowercase().contains("override") {
                    break;
                }
            }
        }
        if !serial.is_empty() {
            self.inner
                .adb_client
                .put_cached_display(&serial, w, h, density);
        }
        (w, h, density)
    }

    fn screen_size(&self) -> (i32, i32) {
        let (w, h, _) = self.screen_metrics();
        (w, h)
    }

    fn device_health(&self) -> Result<Value, String> {
        // A serial may still be cached after unplugging. Verify the selected transport
        // with the existing read-only battery query before collecting other metadata.
        let serial = self.resolve_serial_with(DeviceLookup::Fresh)?;
        let battery = self.inner.adb_client.shell_fast(
            &serial,
            "dumpsys battery",
            Duration::from_secs(20),
        )?;
        let props = self.device_props();
        let (width, height, density) = self.screen_metrics();
        let state = self.screen_state();
        static BAT_RE: OnceLock<Regex> = OnceLock::new();
        let bat_re = BAT_RE.get_or_init(|| Regex::new(r"level:\s*(\d+)").unwrap());
        let level = bat_re
            .captures(&battery.stdout)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().parse::<i32>().unwrap_or(-1))
            .unwrap_or(-1);
        Ok(json!({
            "device_id": serial,
            "model": props.model,
            "manufacturer": props.manufacturer,
            "os_version": props.android_version,
            "sdk_int": props.sdk_int,
            "abi": props.abi,
            "screen_resolution": [width, height],
            "screen_density_dpi": density,
            "screen_awake": state.awake,
            "screen_locked": state.locked,
            "battery_level": level,
            "is_connected": true,
        }))
    }

    fn device_props(&self) -> CachedProps {
        let serial = self.resolve_serial().unwrap_or_default();
        if !serial.is_empty()
            && let Some(props) = self.inner.adb_client.get_cached_props(&serial)
        {
            return props;
        }
        let out = self
            .shell(
                "getprop ro.product.model; getprop ro.product.manufacturer; getprop ro.build.version.release; getprop ro.build.version.sdk; getprop ro.product.cpu.abi",
            )
            .unwrap_or_default();
        let lines: Vec<&str> = out.lines().map(str::trim).collect();
        let props = CachedProps {
            model: lines.first().copied().unwrap_or("").to_string(),
            manufacturer: lines.get(1).copied().unwrap_or("").to_string(),
            android_version: lines.get(2).copied().unwrap_or("").to_string(),
            sdk_int: lines
                .get(3)
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0),
            abi: lines.get(4).copied().unwrap_or("").to_string(),
        };
        if !serial.is_empty() && !props.model.is_empty() {
            self.inner
                .adb_client
                .put_cached_props(&serial, props.clone());
        }
        props
    }

    fn installed_packages(&self, include_system: bool) -> Result<Vec<String>, String> {
        let serial = self.resolve_serial()?;
        if let Some(cached) = self
            .inner
            .adb_client
            .get_cached_packages(&serial, include_system)
        {
            return Ok(cached);
        }
        let cmd = if include_system {
            "cmd package list packages"
        } else {
            "cmd package list packages -3"
        };
        let text = self.shell(cmd)?;
        let mut pkgs: Vec<String> = text
            .lines()
            .filter_map(|l| l.trim().strip_prefix("package:").map(str::to_string))
            .collect();
        pkgs.sort();
        self.inner
            .adb_client
            .put_cached_packages(&serial, include_system, pkgs.clone());
        Ok(pkgs)
    }

    fn capture_processed_screenshot(
        &self,
        include_som: bool,
        refresh_dom: bool,
        observe_mode: Option<&str>,
        crop: Option<[i32; 4]>,
        max_width: Option<u32>,
    ) -> Result<(Vec<u8>, u32, u32, usize, usize), String> {
        let raw = self.adb_bytes(&["exec-out", "screencap", "-p"])?;
        if raw.len() < 100 {
            return Err(
                "screencap returned no image data (secure window or unsupported device)"
                    .to_string(),
            );
        }
        let raw_len = raw.len();
        let som_nodes = if include_som {
            let need_refresh = refresh_dom
                || self
                    .inner
                    .elements
                    .lock()
                    .map(|g| g.is_empty())
                    .unwrap_or(true);
            if need_refresh {
                let mode = observe_mode.unwrap_or("auto");
                let _ = self.observe_core(mode, false, false, false, false, false, None, false);
            }
            Some(self.inner.elements.lock().unwrap().clone())
        } else {
            None
        };
        let crop_tuple = crop.map(|c| (c[0], c[1], c[2], c[3]));
        let (final_bytes, w, h, som_drawn) =
            image::process_screenshot_png(&raw, som_nodes.as_deref(), crop_tuple, max_width)?;
        Ok((final_bytes, w, h, som_drawn, raw_len))
    }

    #[allow(dead_code)]
    fn resolve_target(
        &self,
        index: Option<i32>,
        text: Option<String>,
        x: Option<i32>,
        y: Option<i32>,
        generation: Option<i32>,
    ) -> Result<(i32, i32), String> {
        self.resolve_target_ex(index, text, None, x, y, generation)
    }

    fn resolve_target_ex(
        &self,
        index: Option<i32>,
        text: Option<String>,
        resource_id: Option<String>,
        x: Option<i32>,
        y: Option<i32>,
        generation: Option<i32>,
    ) -> Result<(i32, i32), String> {
        if let Some(expected_gen) = generation {
            let current = self.inner.generation.load(Ordering::SeqCst) as i32;
            if expected_gen != current {
                return Err(format!(
                    "stale observation_generation {} (current {})",
                    expected_gen, current
                ));
            }
        }
        if let (Some(px), Some(py)) = (x, y) {
            return Ok((px, py));
        }
        let nodes = self.inner.elements.lock().unwrap();
        if let Some(idx) = index {
            if idx < 1 || idx as usize > nodes.len() {
                return Err(format!(
                    "index {} out of range ({} elements)",
                    idx,
                    nodes.len()
                ));
            }
            let b = nodes[idx as usize - 1].bounds;
            return Ok(bounds_center(b));
        }
        if let Some(rid) = resource_id
            && !rid.trim().is_empty()
        {
            let needle = rid.trim().to_ascii_lowercase();
            // Exact resource_id or short_id first, then substring match.
            if let Some(node) = nodes.iter().find(|n| {
                n.resource_id.eq_ignore_ascii_case(&needle)
                    || n.short_id().eq_ignore_ascii_case(&needle)
            }) {
                return Ok(bounds_center(node.bounds));
            }
            if let Some(node) = nodes
                .iter()
                .find(|n| n.resource_id.to_ascii_lowercase().contains(&needle))
            {
                return Ok(bounds_center(node.bounds));
            }
            return Err(format!("no element matching resource_id '{}'", rid));
        }
        if let Some(query) = text {
            let needle = query.to_lowercase();
            for node in nodes.iter() {
                let hay = format!("{} {}", node.text, node.desc).to_lowercase();
                if hay.contains(&needle) {
                    let b = node.bounds;
                    return Ok(bounds_center(b));
                }
            }
            return Err(format!("no element matching '{}'", query));
        }
        Err("no target: provide index, text, resource_id, or x/y".to_string())
    }

    fn ocr_capture_and_read(
        &self,
        image_path: Option<String>,
        min_confidence: i32,
    ) -> Result<(String, Vec<OcrBox>), OcrError> {
        let bin = ocr_gate(detect_tesseract())?;
        let path = match image_path {
            Some(value) if !value.trim().is_empty() => value,
            _ => {
                let bytes = self
                    .adb_bytes(&["exec-out", "screencap", "-p"])
                    .map_err(|e| OcrError::Failed {
                        reason: format!("screencap failed: {}", e),
                    })?;
                if bytes.len() < 100 {
                    return Err(OcrError::Failed {
                        reason:
                            "screencap returned no image data (secure window or unsupported device)"
                                .to_string(),
                    });
                }
                let dir = std::env::temp_dir().join("phone_harness_ocr");
                std::fs::create_dir_all(&dir).map_err(|e| OcrError::Failed {
                    reason: format!("cannot create OCR directory: {}", e),
                })?;
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                let saved = dir.join(format!("screen_{}.png", stamp));
                std::fs::write(&saved, &bytes).map_err(|e| OcrError::Failed {
                    reason: format!("cannot write OCR screencap: {}", e),
                })?;
                saved.to_string_lossy().to_string()
            }
        };
        if !std::path::Path::new(&path).is_file() {
            return Err(OcrError::Failed {
                reason: format!("image path is not a file: {}", path),
            });
        }
        let output_base = format!("{}.ocrout", path);
        let args = tesseract_tsv_args(&path, &output_base, "eng");
        let out = new_command(&bin)
            .args(&args)
            .output()
            .map_err(|e| OcrError::Failed {
                reason: format!("tesseract spawn failed: {}", e),
            })?;
        if !out.status.success() {
            return Err(OcrError::Failed {
                reason: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        let tsv_path = format!("{}.tsv", output_base);
        let tsv = std::fs::read_to_string(&tsv_path).map_err(|e| OcrError::Failed {
            reason: format!("cannot read tesseract TSV output: {}", e),
        })?;
        let _ = std::fs::remove_file(&tsv_path);
        Ok((path, parse_tesseract_tsv(&tsv, min_confidence)))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ObserveParams {
    #[serde(default = "default_true")]
    filter_interactive_only: bool,
    #[serde(default)]
    include_raw_image: bool,
    #[serde(default)]
    include_som_image: bool,
    // Offline Tesseract fallback when the accessibility tree carries no text.
    #[serde(default)]
    ocr_fallback: bool,
    /// Observation mode: "uiautomator" (default full XML), "fast" (~200ms View Hierarchy), or "auto" (fast with uiautomator fallback).
    #[serde(default)]
    mode: Option<String>,
    /// Return a compact diff against the previous observation to save tokens.
    #[serde(default)]
    diff_only: bool,
    /// Include Android resource-id short tags (`#id`) in compact_dom lines.
    #[serde(default)]
    include_resource_ids: bool,
    /// Optional downscale width when returning an embedded screenshot.
    #[serde(default)]
    max_width: Option<u32>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TapParams {
    #[serde(default)]
    index: Option<i32>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    observation_generation: Option<i32>,
    #[serde(default)]
    #[allow(dead_code)]
    confirm_destructive: bool,
    /// Optional delay in ms after tapping (before optional observe_after).
    #[serde(default)]
    wait_after_ms: Option<u64>,
    /// When true, immediately observe the screen after tapping and include it in the response.
    #[serde(default)]
    observe_after: bool,
    /// Observation mode used when observe_after is true ("auto", "fast", or "uiautomator").
    #[serde(default)]
    observe_mode: Option<String>,
    /// When observe_after is true, include a compact diff against the previous observation.
    #[serde(default)]
    diff_only: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TypeParams {
    text: String,
    #[serde(default)]
    index: Option<i32>,
    /// Optional target text/content-desc to tap before typing.
    #[serde(default)]
    text_target: Option<String>,
    /// Optional target Android resource-id to tap before typing.
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    observation_generation: Option<i32>,
    #[serde(default = "default_true")]
    clear_existing: bool,
    #[serde(default)]
    press_enter: bool,
    /// Dismiss the on-screen keyboard after typing (KEYCODE_ESCAPE / BACK if shown).
    #[serde(default)]
    hide_keyboard: bool,
    /// Observe the screen immediately after typing.
    #[serde(default)]
    observe_after: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SwipeParams {
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    distance: Option<String>,
    #[serde(default)]
    start_x: Option<i32>,
    #[serde(default)]
    start_y: Option<i32>,
    #[serde(default)]
    end_x: Option<i32>,
    #[serde(default)]
    end_y: Option<i32>,
    #[serde(default = "default_duration")]
    duration_ms: i32,
}

fn default_duration() -> i32 {
    250
}

#[derive(Debug, Deserialize, JsonSchema)]
struct KeyParams {
    key: String,
    /// Optional repeat count (1..=20, default 1) sent in a single shell invocation.
    #[serde(default)]
    repeat: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OpenAppParams {
    app_name: String,
    #[serde(default)]
    stop_existing: bool,
    /// Optional wait in ms for the app window to enter foreground (up to 15000ms).
    #[serde(default)]
    wait_ready_ms: Option<u64>,
    /// Observe the screen immediately after launching the app.
    #[serde(default)]
    observe_after: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AssertParams {
    #[serde(default)]
    assert_text_present: Option<Vec<String>>,
    #[serde(default)]
    assert_text_absent: Option<Vec<String>>,
    #[serde(default)]
    assert_app_package: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitParams {
    #[serde(default)]
    text_present: Option<Vec<String>>,
    #[serde(default)]
    text_absent: Option<Vec<String>>,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    app_package: Option<String>,
    #[serde(default = "default_timeout")]
    timeout_ms: i32,
    #[serde(default = "default_poll")]
    poll_interval_ms: i32,
    /// Use fast View Hierarchy polling (~200ms/poll) instead of slow uiautomator (~2.9s/poll).
    #[serde(default)]
    fast_mode: bool,
}

fn default_timeout() -> i32 {
    5000
}
fn default_poll() -> i32 {
    150
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OpenUrlParams {
    url: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OpenSettingsParams {
    #[serde(default = "default_settings_section")]
    section: String,
}
fn default_settings_section() -> String {
    "settings".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ShellParams {
    command: String,
    /// When true, return stdout/stderr/exit_code cleanly even if the command exits non-zero.
    #[serde(default)]
    allow_nonzero: bool,
    /// Optional execution timeout in milliseconds (default 20000, max 120000).
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Optional character cap for output truncation.
    #[serde(default)]
    max_output_chars: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SettingParams {
    namespace: String,
    key: String,
    #[serde(default)]
    value: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ActivityParams {
    #[serde(default)]
    action: String,
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    component: Option<String>,
}

fn default_limit() -> usize {
    20
}

fn default_record_seconds() -> u64 {
    8
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecordSoundParams {
    #[serde(default = "default_record_seconds")]
    seconds: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SmsParams {
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CallLogParams {
    #[serde(default = "default_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PullParams {
    remote: String,
    local: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PushParams {
    local: String,
    remote: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PermissionParams {
    package: String,
    permission: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TextOnlyParams {
    text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ConfigSetParams {
    key: String,
    value: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScreenshotParams {
    output_path: String,
    /// Draw Set-of-Marks numbered element bounding boxes onto the saved PNG.
    #[serde(default)]
    include_som: bool,
    /// Optional maximum image width in pixels (preserves aspect ratio).
    #[serde(default)]
    max_width: Option<u32>,
    /// Optional crop rectangle [x1, y1, x2, y2] in device pixels.
    #[serde(default)]
    crop: Option<[i32; 4]>,
    /// Refresh the cached UI elements before rendering SoM annotations.
    #[serde(default)]
    refresh_dom: bool,
    /// Observation mode used if refreshing DOM for SoM ("auto", "fast", or "uiautomator").
    #[serde(default)]
    observe_mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OcrParams {
    // Use an existing image; when omitted, a fresh screencap is captured.
    #[serde(default)]
    image_path: Option<String>,
    // Drop Tesseract words below this confidence (0-100).
    #[serde(default)]
    min_confidence: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DismissParams {
    #[serde(default = "default_deny")]
    action: String,
}
fn default_deny() -> String {
    "deny".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LongPressParams {
    #[serde(default)]
    index: Option<i32>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    observation_generation: Option<i32>,
    #[serde(default = "default_long_press")]
    duration_ms: i32,
}
fn default_long_press() -> i32 {
    800
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DoubleTapParams {
    #[serde(default)]
    index: Option<i32>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    observation_generation: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EfficiencyParams {
    #[serde(default = "default_five")]
    optimal_steps: i32,
}
fn default_five() -> i32 {
    5
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SettleParams {
    #[serde(default = "default_two")]
    max_wait_seconds: f64,
    #[serde(default = "default_threshold")]
    settle_threshold: f64,
    /// Stability detection method: "fast" (default View Hierarchy fingerprint), "uiautomator", or "visual" (pixel diff).
    #[serde(default)]
    method: Option<String>,
    /// Delay between stability probes in ms (default 150).
    #[serde(default)]
    poll_interval_ms: Option<u64>,
}
fn default_two() -> f64 {
    2.0
}
fn default_threshold() -> f64 {
    0.01
}

fn default_up() -> String {
    "up".to_string()
}

fn default_max_scrolls() -> i32 {
    10
}

fn default_max_items() -> i32 {
    50
}

fn default_stable_polls() -> i32 {
    2
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScrollUntilParams {
    #[serde(default)]
    text_present: Option<Vec<String>>,
    #[serde(default)]
    text_absent: Option<Vec<String>>,
    #[serde(default)]
    app_package: Option<String>,
    #[serde(default = "default_up")]
    direction: String,
    #[serde(default)]
    distance: Option<String>,
    #[serde(default = "default_duration")]
    duration_ms: i32,
    #[serde(default = "default_max_scrolls")]
    max_scrolls: i32,
    #[serde(default = "default_timeout")]
    timeout_ms: i32,
    #[serde(default = "default_poll")]
    poll_interval_ms: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScrollCollectParams {
    #[serde(default)]
    stop_text_present: Option<Vec<String>>,
    #[serde(default)]
    stop_text_absent: Option<Vec<String>>,
    #[serde(default)]
    app_package: Option<String>,
    #[serde(default = "default_up")]
    direction: String,
    #[serde(default)]
    distance: Option<String>,
    #[serde(default = "default_duration")]
    duration_ms: i32,
    #[serde(default = "default_max_scrolls")]
    max_scrolls: i32,
    #[serde(default = "default_timeout")]
    timeout_ms: i32,
    #[serde(default = "default_poll")]
    poll_interval_ms: i32,
    #[serde(default = "default_max_items")]
    max_items: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StableParams {
    #[serde(default = "default_stable_polls")]
    stable_polls: i32,
    #[serde(default = "default_timeout")]
    timeout_ms: i32,
    #[serde(default = "default_poll")]
    poll_interval_ms: i32,
    /// Use fast View Hierarchy polling (~200ms/poll) instead of full uiautomator.
    #[serde(default)]
    fast_mode: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecordParams {
    output_path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReplayParams {
    trace_path: String,
    #[serde(default = "default_true")]
    enable_self_healing: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CrawlParams {
    #[serde(default)]
    target_package: Option<String>,
    #[serde(default = "default_five")]
    max_depth: i32,
    #[serde(default = "default_budget")]
    step_budget: i32,
    #[serde(default = "default_crawl_dir")]
    output_directory: String,
}
fn default_budget() -> i32 {
    20
}
fn default_crawl_dir() -> String {
    "./crawler_audit".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PackageParams {
    package: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct InstallParams {
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LogsParams {
    #[serde(default = "default_log_lines")]
    lines: i32,
    #[serde(default)]
    filter: Option<String>,
    /// Logcat buffer ("main", "system", "crash", "events", "all").
    #[serde(default)]
    buffer: Option<String>,
    /// Minimum log level ("V", "D", "I", "W", "E", "F").
    #[serde(default)]
    level: Option<String>,
    /// Filter logs to the active PIDs of a specific package name.
    #[serde(default)]
    package: Option<String>,
    /// Clear the logcat buffer before/instead of reading.
    #[serde(default)]
    clear: bool,
}
fn default_log_lines() -> i32 {
    200
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DragParams {
    start_x: i32,
    start_y: i32,
    end_x: i32,
    end_y: i32,
    #[serde(default = "default_drag_duration")]
    duration_ms: i32,
}
fn default_drag_duration() -> i32 {
    500
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BatchParams {
    steps: Vec<Value>,
    #[serde(default)]
    list_elements: bool,
    /// Stop executing remaining steps as soon as one step returns an error.
    #[serde(default)]
    stop_on_error: bool,
    /// When list_elements is true, include a compact diff against the previous observation.
    #[serde(default)]
    diff_only: bool,
    /// Observation mode used for final list_elements ("auto", "fast", or "uiautomator").
    #[serde(default)]
    observe_mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OrientationParams {
    orientation: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LocationParams {
    latitude: f64,
    longitude: f64,
    #[serde(default)]
    accuracy: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScreenRecordParams {
    output_path: String,
    #[serde(default = "default_fps")]
    fps: f64,
}
fn default_fps() -> f64 {
    4.0
}

// ---- v1.0.0 Power-Tool Parameter Structs ------------------------------------

fn default_notif_limit() -> usize {
    30
}
fn default_content_limit() -> usize {
    50
}
fn default_pkg_limit() -> usize {
    200
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ActAndObserveParams {
    /// Action to execute: tap, double_tap, long_press, type, swipe, drag, key, key_combo, open_app, open_url, back, home, delay.
    action: String,
    #[serde(default)]
    index: Option<i32>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    end_x: Option<i32>,
    #[serde(default)]
    end_y: Option<i32>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    distance: Option<String>,
    #[serde(default)]
    duration_ms: Option<i32>,
    #[serde(default)]
    input_text: Option<String>,
    #[serde(default)]
    clear_existing: bool,
    #[serde(default)]
    press_enter: bool,
    #[serde(default)]
    hide_keyboard: bool,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    keys: Option<Vec<String>>,
    #[serde(default)]
    app_name: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    observation_generation: Option<i32>,
    /// Pause in milliseconds after the action before observing (default 180).
    #[serde(default)]
    wait_ms: Option<u64>,
    /// Observation mode: "auto" (default), "fast", or "uiautomator".
    #[serde(default)]
    observe_mode: Option<String>,
    #[serde(default = "default_true")]
    filter_interactive_only: bool,
    #[serde(default)]
    include_resource_ids: bool,
    #[serde(default)]
    diff_only: bool,
    #[serde(default)]
    include_screenshot: bool,
    #[serde(default)]
    include_som: bool,
    #[serde(default)]
    max_width: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ObserveFastParams {
    #[serde(default = "default_true")]
    filter_interactive_only: bool,
    #[serde(default = "default_true")]
    include_resource_ids: bool,
    #[serde(default)]
    diff_only: bool,
    /// Automatically fall back to uiautomator if View Hierarchy yields 0 elements.
    #[serde(default = "default_true")]
    fallback_to_uiautomator: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindElementsParams {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    exact_text: Option<String>,
    #[serde(default)]
    desc: Option<String>,
    #[serde(default)]
    resource_id: Option<String>,
    #[serde(default)]
    class: Option<String>,
    #[serde(default)]
    regex: Option<String>,
    #[serde(default)]
    clickable: Option<bool>,
    #[serde(default)]
    editable: Option<bool>,
    #[serde(default)]
    scrollable: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
    /// Refresh elements before searching (also auto-refreshes if element cache is empty).
    #[serde(default)]
    refresh: bool,
    /// Observation mode when refreshing: "auto" (default), "fast", or "uiautomator".
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TapOcrParams {
    text: String,
    #[serde(default)]
    regex: bool,
    /// 1-based match index when multiple OCR boxes match (default 1).
    #[serde(default)]
    occurrence: Option<usize>,
    #[serde(default)]
    min_confidence: Option<i32>,
    #[serde(default)]
    image_path: Option<String>,
    /// When true, return the matched OCR box and center coordinates without tapping.
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NotificationsParams {
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    include_ongoing: bool,
    #[serde(default = "default_notif_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ClearNotificationsParams {
    /// Specific notification key to cancel; omit to clear all clearable notifications.
    #[serde(default)]
    key: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ContentQueryParams {
    uri: String,
    #[serde(default)]
    projection: Option<Vec<String>>,
    #[serde(default)]
    where_clause: Option<String>,
    #[serde(default)]
    sort: Option<String>,
    #[serde(default = "default_content_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AppInfoParams {
    /// Android package name or friendly alias (e.g. "settings", "chrome", "gcash").
    app_name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListPackagesParams {
    #[serde(default)]
    include_system: bool,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    regex: bool,
    #[serde(default = "default_pkg_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PortForwardParams {
    /// "add", "list", "remove", or "remove_all".
    action: String,
    #[serde(default)]
    local: Option<String>,
    #[serde(default)]
    remote: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PortReverseParams {
    /// "add", "list", "remove", or "remove_all".
    action: String,
    #[serde(default)]
    remote: Option<String>,
    #[serde(default)]
    local: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BroadcastParams {
    action: String,
    #[serde(default)]
    component: Option<String>,
    #[serde(default)]
    uri: Option<String>,
    /// Optional intent extras map (string -> --es, bool -> --ez, integer -> --ei).
    #[serde(default)]
    extras: Option<HashMap<String, Value>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MediaControlParams {
    /// "status", "play", "pause", "play_pause", "next", "previous", "stop", "mute", "volume_up", "volume_down", or "set_volume".
    action: String,
    /// Audio stream for set_volume: "music" (default), "ring", "alarm", "notification", "voice".
    #[serde(default)]
    stream: Option<String>,
    /// Target volume index (0..=15) for set_volume.
    #[serde(default)]
    volume: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitForChangeParams {
    /// Detection method: "fast" (default View Hierarchy fingerprint), "uiautomator", or "visual" (pixel diff).
    #[serde(default)]
    method: Option<String>,
    #[serde(default = "default_timeout")]
    timeout_ms: i32,
    #[serde(default = "default_poll")]
    poll_interval_ms: i32,
    /// Mean normalized pixel difference threshold for "visual" mode (default 0.02).
    #[serde(default)]
    visual_threshold: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ShellBatchParams {
    commands: Vec<String>,
    /// Run all commands concurrently over pooled ADB TCP connections (default true).
    #[serde(default = "default_true")]
    parallel: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// In sequential mode (parallel: false), stop on first non-zero exit code.
    #[serde(default)]
    stop_on_error: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FileOpsParams {
    /// Operation: "stat", "list", "exists", "read_text", "write_text", "mkdir", "rm", "mv", "cp".
    op: String,
    path: String,
    #[serde(default)]
    dest: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    max_bytes: Option<usize>,
    #[serde(default)]
    recursive: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TakeScreenshotV2Params {
    /// Optional maximum output width in pixels (e.g. 540 shrinks PNG size ~70%).
    #[serde(default)]
    max_width: Option<u32>,
    /// Optional crop rectangle [x1, y1, x2, y2] in device pixels.
    #[serde(default)]
    crop: Option<[i32; 4]>,
    /// Render Set-of-Marks numbered element boxes in pure Rust.
    #[serde(default)]
    include_som: bool,
    /// Refresh DOM elements before drawing SoM boxes.
    #[serde(default)]
    refresh_dom: bool,
    /// Observation mode if refreshing DOM: "auto" (default), "fast", or "uiautomator".
    #[serde(default)]
    observe_mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct KeyComboParams {
    /// Sequence of key names or codes to press simultaneously (e.g. ["CTRL_LEFT", "A"]).
    keys: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct BenchmarkParams {
    /// Number of iterations per probe (1..=10, default 3).
    #[serde(default)]
    iterations: Option<u32>,
    /// Include slow uiautomator dump in benchmark (default false).
    #[serde(default)]
    include_uiautomator: bool,
    /// Include PNG screencap in benchmark (default true).
    #[serde(default = "default_true")]
    include_screencap: bool,
}

// Device lifecycle registry. Small JSON file in the user home, no external store.
const REGISTRY_DIR: &str = ".phone_harness";
const REGISTRY_FILE: &str = "devices.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
struct DeviceEntry {
    serial: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
struct DeviceRegistry {
    #[serde(default = "registry_version")]
    version: u32,
    #[serde(default)]
    entries: Vec<DeviceEntry>,
    #[serde(default)]
    primary: String,
    #[serde(default)]
    last_pairing: Option<String>,
}

fn registry_version() -> u32 {
    1
}

impl DeviceRegistry {
    fn new() -> Self {
        Self {
            version: registry_version(),
            ..Default::default()
        }
    }

    fn normalize(mut self) -> Self {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for entry in self.entries.into_iter().rev() {
            let serial = entry.serial.trim();
            if !valid_serial(serial) || !seen.insert(serial.to_string()) {
                continue;
            }
            entries.push(DeviceEntry {
                serial: serial.to_string(),
                label: entry.label.trim().to_string(),
                endpoint: entry.endpoint.trim().to_string(),
            });
        }
        entries.reverse();
        self.entries = entries;
        self.primary = self.primary.trim().to_string();
        if !self.primary.is_empty() && !self.entries.iter().any(|e| e.serial == self.primary) {
            self.primary.clear();
        }
        self.last_pairing = self
            .last_pairing
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self
    }

    fn upsert(&mut self, serial: &str, endpoint: &str, label: &str) {
        let serial = serial.trim().to_string();
        if serial.is_empty() {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|e| e.serial == serial) {
            if !endpoint.trim().is_empty() {
                entry.endpoint = endpoint.trim().to_string();
            }
            if !label.trim().is_empty() {
                entry.label = label.trim().to_string();
            }
        } else {
            self.entries.push(DeviceEntry {
                serial: serial.clone(),
                label: label.trim().to_string(),
                endpoint: endpoint.trim().to_string(),
            });
        }
        if self.primary.is_empty() {
            self.primary = serial;
        }
    }

    fn forget(&mut self, serial: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.serial != serial);
        let removed = self.entries.len() != before;
        if self.primary == serial {
            self.primary = self
                .entries
                .first()
                .map(|entry| entry.serial.clone())
                .unwrap_or_default();
        }
        removed
    }
}

fn parse_registry(text: &str) -> DeviceRegistry {
    match serde_json::from_str::<DeviceRegistry>(text) {
        Ok(registry) => registry.normalize(),
        Err(_) => DeviceRegistry::new(),
    }
}

fn registry_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("PHONE_HARNESS_HOME") {
        let dir = std::path::PathBuf::from(dir);
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    for key in ["USERPROFILE", "HOME"] {
        if let Some(home) = std::env::var_os(key) {
            let home = std::path::PathBuf::from(home);
            if !home.as_os_str().is_empty() {
                return home.join(REGISTRY_DIR);
            }
        }
    }
    std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(REGISTRY_DIR)
}

fn registry_path() -> std::path::PathBuf {
    registry_dir().join(REGISTRY_FILE)
}

fn load_registry() -> DeviceRegistry {
    match std::fs::read_to_string(registry_path()) {
        Ok(text) => parse_registry(&text),
        Err(_) => DeviceRegistry::new(),
    }
}

fn save_registry(registry: &DeviceRegistry) -> Result<(), String> {
    let path = registry_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create registry directory: {}", e))?;
    }
    let text = serde_json::to_string_pretty(registry)
        .map_err(|e| format!("cannot encode registry: {}", e))?;
    std::fs::write(&path, text).map_err(|e| format!("cannot write registry: {}", e))
}

fn valid_port(port: &str) -> bool {
    port.parse::<u16>().is_ok_and(|value| value > 0)
}

fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('[') && host.ends_with(']') {
        let inner = &host[1..host.len() - 1];
        return !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.');
    }
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

fn split_host_port(value: &str) -> Option<(&str, &str)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with('[') {
        let close = value.find(']')?;
        if value.as_bytes().get(close + 1) != Some(&b':') {
            return None;
        }
        let host = &value[..=close];
        let port = &value[close + 2..];
        if valid_host(host) && valid_port(port) {
            return Some((host, port));
        }
        return None;
    }
    let (host, port) = value.rsplit_once(':')?;
    if valid_host(host) && valid_port(port) {
        Some((host, port))
    } else {
        None
    }
}

fn valid_endpoint(value: &str) -> bool {
    split_host_port(value).is_some()
}

fn valid_serial(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_whitespace) {
        return false;
    }
    if value.contains(':') {
        return valid_endpoint(value);
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn serial_pin() -> Option<String> {
    for key in ["PHONE_HARNESS_SERIAL", "ANDROID_SERIAL"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim().to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

const MAX_SCROLLS: i32 = 50;
const MAX_ITEMS: i32 = 200;
const MAX_TIMEOUT_MS: i32 = 60_000;
const MAX_POLL_MS: i32 = 5_000;
const MAX_STABLE_POLLS: i32 = 20;
const MAX_STABILITY_POLLS: u32 = 200;

#[derive(Clone, Debug)]
struct Observation {
    dom: String,
    package: String,
}

#[derive(Clone, Debug, Default)]
struct ScrollCondition {
    text_present: Vec<String>,
    text_absent: Vec<String>,
    app_package: Option<String>,
}

impl ScrollCondition {
    fn matches(&self, dom: &str, package: &str) -> bool {
        let haystack = dom.to_lowercase();
        self.text_present.iter().all(|t| haystack.contains(t))
            && self.text_absent.iter().all(|t| !haystack.contains(t))
            && self
                .app_package
                .as_ref()
                .is_none_or(|want| package.eq_ignore_ascii_case(want))
    }
}

fn normalize_terms(terms: Option<Vec<String>>) -> Vec<String> {
    terms
        .unwrap_or_default()
        .into_iter()
        .map(|term| term.trim().to_lowercase())
        .filter(|term| !term.is_empty())
        .collect()
}

fn scroll_direction(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "down" => "down",
        "left" => "left",
        "right" => "right",
        _ => "up",
    }
}

fn scroll_distance(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| v == "short" || v == "long")
}

fn bounded_scrolls(value: i32) -> u32 {
    value.clamp(1, MAX_SCROLLS) as u32
}

fn bounded_items(value: i32) -> usize {
    value.clamp(1, MAX_ITEMS) as usize
}

fn bounded_timeout(value: i32) -> Duration {
    Duration::from_millis(value.clamp(1, MAX_TIMEOUT_MS) as u64)
}

fn bounded_poll(value: i32) -> Duration {
    Duration::from_millis(value.clamp(1, MAX_POLL_MS) as u64)
}

fn scroll_stop_reason(
    scrolls: u32,
    max_scrolls: u32,
    elapsed: Duration,
    timeout: Duration,
    collected: usize,
    max_items: Option<usize>,
) -> Option<&'static str> {
    if max_items.is_some_and(|limit| collected >= limit) {
        return Some("max_items");
    }
    if scrolls >= max_scrolls {
        return Some("max_scrolls");
    }
    if elapsed >= timeout {
        return Some("timeout");
    }
    None
}

fn resolve_pair_endpoint(requested: &str) -> Result<String, String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Err("pairing endpoint is required".to_string());
    }
    if valid_endpoint(requested) {
        return Ok(requested.to_string());
    }
    let output = new_command(&adb_bin())
        .arg("mdns")
        .arg("services")
        .output()
        .map_err(|e| format!("adb mdns services failed: {}", e))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let needle = requested.to_lowercase();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let name_match = fields
            .first()
            .is_some_and(|field| field.to_lowercase() == needle);
        let type_match = fields
            .get(1)
            .is_some_and(|field| field.to_lowercase().contains(&needle));
        if !name_match && !type_match {
            continue;
        }
        for field in &fields {
            if valid_endpoint(field) {
                return Ok(field.trim().to_string());
            }
        }
    }
    Err(format!(
        "cannot resolve '{}' as host:port or discovered mDNS pairing service",
        requested
    ))
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PairParams {
    endpoint: String,
    code: String,
    #[serde(default)]
    label: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ConnectParams {
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    label: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SerialParams {
    serial: String,
}

fn labels_from_dom(dom: &str) -> Vec<String> {
    dom.lines()
        .filter_map(|line| {
            let start = line.find(" \"")? + 2;
            let rest = &line[start..];
            let end = rest.find("\" {")?;
            let label = &rest[..end];
            (!label.is_empty()).then(|| label.to_string())
        })
        .collect()
}

fn stability_update(previous: &str, current: &str, consecutive: u32, required: u32) -> (u32, bool) {
    if current != previous {
        return (0, false);
    }
    let next = consecutive + 1;
    (next, next >= required)
}

/// Built-in harness version. Kept in sync with the Cargo package version at
/// compile time so the offline update check never needs a network request.
const PHONE_HARNESS_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Local, on-disk configuration. All fields are optional so an absent or
/// partial config file still yields a usable default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PhoneConfig {
    #[serde(default)]
    platform: String,
    #[serde(default)]
    adb: String,
    #[serde(default)]
    serial: String,
}

/// Only these keys may be written through `phone_config_set`.
fn valid_config_key(key: &str) -> bool {
    matches!(key, "platform" | "adb" | "serial")
}

/// Parse a config file body. Malformed or partial files fall back to defaults
/// rather than failing the tools that read them.
fn parse_config(text: &str) -> PhoneConfig {
    serde_json::from_str(text).unwrap_or_default()
}

fn home_dir() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value);
            if !path.as_os_str().is_empty() {
                return path;
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn config_path() -> PathBuf {
    home_dir().join(".phone_harness").join("config.json")
}

/// Apply a validated key/value pair to the in-memory config. The caller is
/// responsible for calling `valid_config_key` first.
fn set_config_value(config: &mut PhoneConfig, key: &str, value: &str) {
    match key {
        "platform" => config.platform = value.to_string(),
        "adb" => config.adb = value.to_string(),
        "serial" => config.serial = value.to_string(),
        _ => {}
    }
}

fn read_config() -> (PhoneConfig, bool) {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => (parse_config(&text), true),
        Err(_) => (PhoneConfig::default(), false),
    }
}

fn error_result(message: &str) -> String {
    json!({"status": "error", "message": message}).to_string()
}

fn ok_result(value: Value) -> String {
    json!({"status": "success", "result": value}).to_string()
}

const WATCH_DEFAULT_FPS: i32 = 2;
const WATCH_MIN_FPS: i32 = 1;
const WATCH_MAX_FPS: i32 = 4;
const WATCH_DEFAULT_SECONDS: i32 = 30;
const WATCH_MIN_SECONDS: i32 = 1;
const WATCH_MAX_SECONDS: i32 = 120;
const WATCH_DEFAULT_TIMEOUT_SECONDS: i32 = 300;
const WATCH_MAX_TIMEOUT_SECONDS: i32 = 3600;
const WATCH_MAX_SESSIONS: usize = 64;
const WATCH_SETUP_HINT: &str = "Set PHONE_HARNESS_WATCH_SCRIPT to the local watch.py path (it must support --engine local) and PHONE_HARNESS_PYTHON to a Python interpreter if 'python' is not on PATH. No cloud fallback is used.";
const FFMPEG_INSTALL_HINT: &str = "Install ffmpeg locally and make it available on PATH (Windows: winget install --id Gyan.FFmpeg, macOS: brew install ffmpeg, Debian/Ubuntu: apt install ffmpeg), or set PATH so the existing screen recorder can find it.";

fn default_watch_fps() -> i32 {
    WATCH_DEFAULT_FPS
}
fn default_watch_seconds() -> i32 {
    WATCH_DEFAULT_SECONDS
}
fn default_watch_detail() -> String {
    "balanced".to_string()
}
fn default_watch_timeout() -> i32 {
    WATCH_DEFAULT_TIMEOUT_SECONDS
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WatchSource {
    Url(String),
    Path(String),
}

impl WatchSource {
    fn label(&self) -> &'static str {
        match self {
            WatchSource::Url(_) => "url",
            WatchSource::Path(_) => "path",
        }
    }
}

#[derive(Clone, Debug)]
struct WatchSession {
    session_id: String,
    started: Instant,
    deadline_ms: u64,
    max_seconds: i32,
    frames_dir: String,
    video_path: String,
    fps: i32,
    source: WatchSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct WatchFrame {
    path: String,
    timestamp: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct TranscriptCue {
    timestamp: String,
    text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WatchReport {
    answer: String,
    frames: Vec<WatchFrame>,
    transcript_present: bool,
    transcript_cues: Vec<TranscriptCue>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WatchStartParams {
    url: Option<String>,
    path: Option<String>,
    #[serde(default = "default_watch_fps")]
    fps: i32,
    #[serde(default = "default_watch_seconds")]
    max_seconds: i32,
    output_path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WatchStopParams {
    session_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WatchAnalyzeParams {
    video_path: String,
    question: String,
    #[serde(default = "default_watch_detail")]
    detail: String,
    #[serde(default = "default_watch_timeout")]
    timeout_seconds: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WatchParams {
    url: Option<String>,
    path: Option<String>,
    #[serde(default = "default_watch_fps")]
    fps: i32,
    #[serde(default = "default_watch_seconds")]
    max_seconds: i32,
    output_path: Option<String>,
    question: String,
    #[serde(default = "default_watch_detail")]
    detail: String,
    #[serde(default = "default_watch_timeout")]
    timeout_seconds: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ScreenSecurityParams {
    /// Local PNG paths to analyze. When omitted, a live screencap is captured.
    #[serde(default)]
    images: Option<Vec<String>>,
    /// Directory of captured PNG frames (for example a watch frames_dir).
    #[serde(default)]
    frames_dir: Option<String>,
    /// Maximum frames to analyze (1-12, default 3).
    #[serde(default = "default_security_frames")]
    max_frames: i32,
}

fn watch_error(message: &str, session_id: Option<&str>) -> String {
    let mut value = json!({"status": "error", "message": message});
    if let Some(id) = session_id {
        value["session_id"] = json!(id);
    }
    value.to_string()
}

fn watch_error_detail(message: &str, session_id: Option<&str>, detail: &str) -> String {
    let mut value = json!({"status": "error", "message": message, "detail": detail});
    if let Some(id) = session_id {
        value["session_id"] = json!(id);
    }
    value.to_string()
}

/// Same explicit error, plus the metadata evidence that explains it.
fn watch_error_security(message: &str, session_id: &str, detail: &str, security: Value) -> String {
    json!({
        "status": "error",
        "message": message,
        "detail": detail,
        "session_id": session_id,
        "security": security
    })
    .to_string()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn validate_watch_source(url: Option<&str>, path: Option<&str>) -> Result<WatchSource, String> {
    let url = url.map(str::trim).filter(|value| !value.is_empty());
    let path = path.map(str::trim).filter(|value| !value.is_empty());
    match (url, path) {
        (Some(_), Some(_)) => Err("provide exactly one of url or path".to_string()),
        (None, None) => Err("one of url or path is required".to_string()),
        (Some(value), None) => {
            let lower = value.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                return Err("url must start with http:// or https://".to_string());
            }
            Ok(WatchSource::Url(value.to_string()))
        }
        (None, Some(value)) => {
            let lower = value.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                return Err(
                    "path must be a local file path, not a URL; use url instead".to_string()
                );
            }
            Ok(WatchSource::Path(value.to_string()))
        }
    }
}

fn validate_watch_fps(fps: i32) -> Result<i32, String> {
    if (WATCH_MIN_FPS..=WATCH_MAX_FPS).contains(&fps) {
        Ok(fps)
    } else {
        Err(format!(
            "fps must be between {} and {}",
            WATCH_MIN_FPS, WATCH_MAX_FPS
        ))
    }
}

fn validate_watch_seconds(seconds: i32) -> Result<i32, String> {
    if (WATCH_MIN_SECONDS..=WATCH_MAX_SECONDS).contains(&seconds) {
        Ok(seconds)
    } else {
        Err(format!(
            "max_seconds must be between {} and {}",
            WATCH_MIN_SECONDS, WATCH_MAX_SECONDS
        ))
    }
}

fn validate_watch_timeout(seconds: i32) -> Result<i32, String> {
    if !(1..=WATCH_MAX_TIMEOUT_SECONDS).contains(&seconds) {
        Err(format!(
            "timeout_seconds must be between 1 and {}",
            WATCH_MAX_TIMEOUT_SECONDS
        ))
    } else {
        Ok(seconds)
    }
}

fn validate_watch_detail(detail: &str) -> Result<String, String> {
    let normalized = detail.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "transcript" | "efficient" | "balanced" => Ok(normalized),
        _ => Err("detail must be transcript, efficient, or balanced".to_string()),
    }
}

fn validate_watch_question(question: &str) -> Result<String, String> {
    if question.trim().is_empty() {
        Err("question is required".to_string())
    } else {
        Ok(question.to_string())
    }
}

fn watch_open_command(source: &WatchSource) -> String {
    match source {
        WatchSource::Url(url) => format!(
            "am start -a android.intent.action.VIEW -d {}",
            shell_quote(url)
        ),
        WatchSource::Path(path) => format!(
            "am start -a android.intent.action.VIEW -t video/* -d {}",
            shell_quote(path)
        ),
    }
}

fn watch_video_path(output_path: Option<&str>, session_id: &str) -> String {
    match output_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => path.to_string(),
        None => std::env::temp_dir()
            .join(format!("oc_watch_{}.mp4", session_id))
            .to_string_lossy()
            .to_string(),
    }
}

fn watch_ffmpeg_args(frames_dir: &str, fps: f64, output: &str) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-framerate".to_string(),
        fps.to_string(),
        "-i".to_string(),
        format!(
            "{}/frame_%05d.png",
            frames_dir.trim_end_matches(['/', '\\'])
        ),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        output.to_string(),
    ]
}

fn count_watch_frames(dir: &str) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("png"))
                .count() as u64
        })
        .unwrap_or(0)
}

fn watch_script() -> String {
    if let Ok(value) = std::env::var("PHONE_HARNESS_WATCH_SCRIPT") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    "watch.py".to_string()
}

fn watch_python() -> String {
    if let Ok(value) = std::env::var("PHONE_HARNESS_PYTHON") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    "python".to_string()
}

fn watch_args(
    script: &str,
    source: &str,
    detail: &str,
    question: &str,
    out_dir: &str,
) -> Vec<String> {
    vec![
        script.to_string(),
        source.to_string(),
        "--engine".to_string(),
        "local".to_string(),
        "--detail".to_string(),
        detail.to_string(),
        "--question".to_string(),
        question.to_string(),
        "--out-dir".to_string(),
        out_dir.to_string(),
    ]
}

fn watch_out_dir() -> String {
    std::env::temp_dir()
        .join(format!("oc_watch_report_{}", now_ms()))
        .to_string_lossy()
        .to_string()
}

fn run_bounded_command(mut cmd: Command, timeout: Duration) -> Result<Output, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("watch script spawn failed: {}", e))?;
    // Drain both pipes while the child runs. A full pipe would block a
    // chatty child forever and make a healthy run look like a timeout.
    let out_reader = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let err_reader = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "watch script timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("watch script wait failed: {}", e)),
        }
    };
    let stdout = out_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = err_reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn find_watch_report(out_dir: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = match std::fs::read_dir(out_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("txt")
                    })
            })
            .collect(),
        Err(_) => return None,
    };
    candidates.sort();
    let preferred = candidates.iter().find(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("report"))
    });
    preferred.cloned().or_else(|| candidates.into_iter().next())
}

fn is_watch_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".webp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn parse_watch_timestamp(value: &str) -> Option<String> {
    let stamp = value
        .trim()
        .trim_matches(|c: char| matches!(c, '[' | ']' | '|' | '(' | ')' | ' '));
    let pattern = Regex::new(r"^\d{1,3}:\d{2}(?::\d{2})?(?:\.\d+)?$|^\d+(?:\.\d+)?s$").unwrap();
    if pattern.is_match(stamp) {
        Some(stamp.to_string())
    } else {
        None
    }
}

fn parse_watch_frame_line(line: &str) -> Option<WatchFrame> {
    let body = line
        .trim()
        .trim_start_matches(['-', '*', '>', ' ', '\t'])
        .trim();
    if body.is_empty() {
        return None;
    }
    let (path, stamp) = if body.starts_with('|') {
        let cells: Vec<&str> = body
            .split('|')
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect();
        if cells.len() < 2 {
            return None;
        }
        (cells[0], cells[1])
    } else if let Some((left, right)) = body.rsplit_once('@') {
        (left.trim(), right.trim())
    } else if let Some((left, right)) = body.split_once(" (t=") {
        let path = left.trim().trim_matches('`');
        let stamp = right
            .split(',')
            .next()
            .unwrap_or(right)
            .trim_end_matches(')')
            .trim();
        (path, stamp)
    } else {
        return None;
    };
    if !is_watch_image_path(path) {
        return None;
    }
    Some(WatchFrame {
        path: path.to_string(),
        timestamp: parse_watch_timestamp(stamp)?,
    })
}

fn parse_transcript_cue(line: &str) -> Option<TranscriptCue> {
    let text = line.trim();
    if text.starts_with('[')
        && let Some(end) = text.find(']')
    {
        let stamp = parse_watch_timestamp(&text[1..end])?;
        return Some(TranscriptCue {
            timestamp: stamp,
            text: text[end + 1..].trim().to_string(),
        });
    }
    if let Some((start, rest)) = text.split_once(" --> ") {
        let stamp = parse_watch_timestamp(start)?;
        let end_stamp =
            Regex::new(r"^(?:\d{1,3}:\d{2}(?::\d{2})?(?:\.\d+)?|\d+(?:\.\d+)?s)\s+").unwrap();
        let body = match end_stamp.find(rest) {
            Some(matched) => &rest[matched.end()..],
            None => rest,
        };
        return Some(TranscriptCue {
            timestamp: stamp,
            text: body.trim().to_string(),
        });
    }
    None
}

fn watch_heading(line: &str) -> Option<String> {
    let text = line.trim();
    if !text.starts_with('#') {
        return None;
    }
    let heading = text
        .trim_start_matches('#')
        .trim()
        .trim_end_matches(':')
        .trim()
        .to_ascii_lowercase();
    if heading.is_empty() {
        None
    } else {
        Some(heading)
    }
}

fn parse_watch_report(report: &str) -> WatchReport {
    let mut answer_lines: Vec<String> = Vec::new();
    let mut frames = Vec::new();
    let mut cues = Vec::new();
    let mut in_answer = false;

    for raw in report.lines() {
        let line = raw.trim();
        if line.is_empty() {
            if in_answer {
                answer_lines.push(String::new());
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("Answer:")
            .or_else(|| line.strip_prefix("answer:"))
        {
            in_answer = true;
            let rest = rest.trim();
            if !rest.is_empty() {
                answer_lines.push(rest.to_string());
            }
            continue;
        }
        if let Some(heading) = watch_heading(line) {
            in_answer = heading.contains("answer");
            continue;
        }
        if in_answer {
            answer_lines.push(line.to_string());
        }
        if let Some(frame) = parse_watch_frame_line(line) {
            frames.push(frame);
        }
        if let Some(cue) = parse_transcript_cue(line) {
            cues.push(cue);
        }
    }
    while answer_lines.last().is_some_and(String::is_empty) {
        answer_lines.pop();
    }
    WatchReport {
        answer: answer_lines.join("\n"),
        frames,
        // Only real cue lines count. A section heading or the "fallback
        // disabled" placeholder is not a transcript.
        transcript_present: !cues.is_empty(),
        transcript_cues: cues,
    }
}

// ---------------------------------------------------------------------------
// Screen security: metadata first, pixels second, unknown stays unknown.
//
// A black frame proves nothing by itself. FLAG_SECURE (0x00002000) on the
// target window is direct evidence; a protected SurfaceFlinger layer is
// indirect evidence; everything else is honestly unclassified.
// ---------------------------------------------------------------------------

const FLAG_SECURE_BIT: u32 = 0x0000_2000;
const BLACK_CHANNEL_MAX: u8 = 8;
const BLACK_FRAME_MIN_RATIO: f64 = 0.995;
const SECURITY_DEFAULT_FRAMES: i32 = 3;
const SECURITY_MAX_FRAMES: i32 = 12;
const SECURITY_SNIPPET_LIMIT: usize = 400;
const SECURITY_DUMP_LIMIT: usize = 2_000_000;
const SURFACE_DUMP_LIMIT: usize = 4_000_000;
const PNG_MAX_PIXELS: u64 = 24_000_000;
const PNG_MAX_INFLATED_BYTES: usize = 96 * 1024 * 1024;
const UNIQUE_COLOR_LIMIT: usize = 1_048_576;

/// Three-valued answer: a missing flag is never reported as false.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TriState {
    True,
    False,
    #[default]
    Unknown,
}

impl TriState {
    fn as_str(self) -> &'static str {
        match self {
            TriState::True => "true",
            TriState::False => "false",
            TriState::Unknown => "unknown",
        }
    }
}

impl Serialize for TriState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum SecurityClass {
    SecureConfirmed,
    ProtectedContentIndicated,
    SourceInaccessible,
    #[default]
    BlackUnclassified,
    BlackContentLikely,
    ContentVisible,
}

fn default_security_frames() -> i32 {
    SECURITY_DEFAULT_FRAMES
}

fn bounded_security_frames(value: i32) -> usize {
    value.clamp(1, SECURITY_MAX_FRAMES) as usize
}

fn trim_snippet(text: &str) -> String {
    let trimmed = text.trim();
    let mut out: String = trimmed.chars().take(SECURITY_SNIPPET_LIMIT).collect();
    if trimmed.chars().count() > SECURITY_SNIPPET_LIMIT {
        out.push('…');
    }
    out
}

fn round_to(value: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (value * factor).round() / factor
}

/// Hex flag values (`0x…`, `#…`, bare 6+ hex digits) are exact bitfields.
fn parse_hex_flags(value: &str) -> Option<u32> {
    let value = value.trim();
    if let Some(rest) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .or_else(|| value.strip_prefix('#'))
    {
        if !rest.is_empty() && rest.len() <= 8 && rest.chars().all(|c| c.is_ascii_hexdigit()) {
            return u32::from_str_radix(rest, 16).ok();
        }
        return None;
    }
    if value.len() >= 6 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        return u32::from_str_radix(value, 16).ok();
    }
    None
}

/// Decide the secure bit from a dumpsys `fl=` value.
///
/// Hex is a full bitfield. A symbolic list (`fl=KEEP_SCREEN_ON LAYOUT_IN_SCREEN
/// SECURE …`, API 30 prints names, not hex) is exhaustive for the flags a build
/// prints, so the absence of SECURE there is a real false. An empty or
/// unparseable value stays unknown — a missing flag is never false.
fn flag_secure(value: &str) -> Option<bool> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(bits) = parse_hex_flags(value) {
        return Some(bits & FLAG_SECURE_BIT != 0);
    }
    // A malformed hex value is unknown; it is not a symbolic list.
    if value.starts_with("0x") || value.starts_with("0X") || value.starts_with('#') {
        return None;
    }
    let mut seen = false;
    for token in value.split(|c: char| c == '|' || c.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        seen = true;
        let upper = token.to_ascii_uppercase();
        if upper.strip_prefix("FLAG_").unwrap_or(upper.as_str()) == "SECURE" {
            return Some(true);
        }
    }
    if seen { Some(false) } else { None }
}

/// Read the whole `fl=` value of a line, ignoring `pfl=` and stopping before a
/// following `pfl=` token so a symbol list is kept intact.
fn flag_value(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (idx, _) in line.match_indices("fl=") {
        let prev_ok = match idx.checked_sub(1).and_then(|i| bytes.get(i)) {
            None => true,
            Some(byte) => !(byte.is_ascii_alphanumeric() || *byte == b'_'),
        };
        if !prev_ok {
            continue;
        }
        let rest = &line[idx + 3..];
        let rest = match rest.find(" pfl=") {
            Some(pos) => &rest[..pos],
            None => rest,
        };
        let rest = rest.trim_end_matches(['}', ',', ' ']).trim();
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Foreground {
    package: String,
    activity: String,
    component: String,
    source: String,
    line: String,
}

/// Split `com.example/.Main` or `com.example/com.example.Main` into package and
/// fully qualified activity.
fn parse_component_token(token: &str) -> Option<(String, String)> {
    let token = token.trim_matches(|c: char| c == '{' || c == '}' || c == ',');
    let (package, class) = token.split_once('/')?;
    if package.is_empty() || class.is_empty() {
        return None;
    }
    if !package
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
    {
        return None;
    }
    let class = class.trim_matches(|c: char| c == '}' || c == ',' || c == ':');
    if class.is_empty()
        || !class
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '$')
    {
        return None;
    }
    let activity = if class.starts_with('.') {
        format!("{}{}", package, class)
    } else if class.contains('.') {
        class.to_string()
    } else {
        format!("{}.{}", package, class)
    };
    Some((package.to_string(), activity))
}

fn parse_foreground_activity(text: &str) -> Option<Foreground> {
    const KEYS: &[&str] = &[
        "topResumedActivity=",
        "mResumedActivity:",
        "ResumedActivity:",
        "mFocusedApp=",
        "mCurrentFocus=",
    ];
    for key in KEYS {
        for line in text.lines() {
            let Some(pos) = line.find(key) else { continue };
            let rest = &line[pos + key.len()..];
            for token in rest.split_whitespace() {
                let Some((package, activity)) = parse_component_token(token) else {
                    continue;
                };
                return Some(Foreground {
                    component: format!("{}/{}", package, activity),
                    package,
                    activity,
                    source: key.trim_end_matches(['=', ':']).to_string(),
                    line: trim_snippet(line),
                });
            }
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowRecord {
    header: String,
    flags_line: Option<String>,
    package: String,
    activity: String,
    flags_raw: Option<String>,
    secure: Option<bool>,
}

/// Parse `dumpsys window windows` blocks. Only `Window #N` headers are real
/// windows; `mCurrentFocus=Window{…}` lines are not, so they cannot inject an
/// unknown flag state into a package match.
fn parse_windows(text: &str) -> Vec<WindowRecord> {
    let mut records: Vec<WindowRecord> = Vec::new();
    let mut current: Option<WindowRecord> = None;
    for line in text.lines() {
        if line.contains("Window #")
            && let Some((_, rest)) = line.split_once("Window{")
        {
            if let Some(previous) = current.take() {
                records.push(previous);
            }
            for token in rest.split_whitespace() {
                if let Some((package, activity)) = parse_component_token(token) {
                    current = Some(WindowRecord {
                        header: trim_snippet(line),
                        flags_line: None,
                        package,
                        activity,
                        flags_raw: None,
                        secure: None,
                    });
                    break;
                }
            }
            continue;
        }
        if let Some(record) = current.as_mut()
            && record.flags_raw.is_none()
            && let Some(value) = flag_value(line)
        {
            record.secure = flag_secure(&value);
            record.flags_raw = Some(value);
            record.flags_line = Some(trim_snippet(line));
        }
    }
    if let Some(previous) = current.take() {
        records.push(previous);
    }
    records
}

fn matching_windows<'a>(
    foreground: &Foreground,
    windows: &'a [WindowRecord],
) -> Vec<&'a WindowRecord> {
    let exact: Vec<&WindowRecord> = windows
        .iter()
        .filter(|window| window.activity == foreground.activity)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    windows
        .iter()
        .filter(|window| window.package == foreground.package)
        .collect()
}

fn window_secure_state(foreground: Option<&Foreground>, windows: &[WindowRecord]) -> TriState {
    let Some(foreground) = foreground else {
        return TriState::Unknown;
    };
    let matched = matching_windows(foreground, windows);
    if matched.is_empty() {
        return TriState::Unknown;
    }
    if matched.iter().any(|window| window.secure == Some(true)) {
        return TriState::True;
    }
    if matched.iter().all(|window| window.secure == Some(false)) {
        return TriState::False;
    }
    TriState::Unknown
}

#[derive(Clone, Debug, Default)]
struct SurfaceEvidence {
    layers: Vec<String>,
    snippets: Vec<String>,
    protected: Option<bool>,
}

/// Real SurfaceFlinger layer headers: `* Layer 0x… (name#0)` in the full dump,
/// `+ Layer`/`- Output Layer` in other builds, `Layer 0x` in older ones.
fn layer_header(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("* Layer ")
        || trimmed.starts_with("+ Layer ")
        || trimmed.starts_with("- Output Layer ")
        || trimmed.starts_with("Layer 0x")
}

/// `key value`, `key=value` or `key: value` with a boolean payload.
fn marker_bool(lower: &str, key: &str) -> Option<bool> {
    let mut start = 0usize;
    while let Some(pos) = lower[start..].find(key) {
        let idx = start + pos;
        let rest = lower[idx + key.len()..]
            .trim_start_matches([' ', '\t', '=', ':'])
            .to_ascii_lowercase();
        if rest.starts_with("true") || rest.starts_with('1') {
            return Some(true);
        }
        if rest.starts_with("false") || rest.starts_with('0') {
            return Some(false);
        }
        start = idx + key.len();
    }
    None
}

/// Explicit per-layer marking on a layer attribute line. Absence is not false.
fn protection_marker(line: &str) -> Option<bool> {
    let lower = line.to_ascii_lowercase();
    if let Some(value) = marker_bool(&lower, "issecure") {
        return Some(value);
    }
    if lower.contains("[secure]") || lower.contains("(secure)") || lower.contains("(protected)") {
        return Some(true);
    }
    None
}

/// Per-layer secure evidence for the foreground activity.
///
/// Only markers that sit inside a layer block whose header names the foreground
/// activity count; when no such layer exists, package-level layers are used.
/// The display composition block reports its own `isSecure=true` even on a
/// normal screen, so those lines must never be read as layer evidence.
fn surface_protection(list: &str, dump: &str, package: &str, activity: &str) -> SurfaceEvidence {
    let mut evidence = SurfaceEvidence::default();
    if package.is_empty() {
        return evidence;
    }
    evidence.layers = list
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && line.contains(package))
        .take(32)
        .map(trim_snippet)
        .collect();
    // A package can hold several activities; a layer for a sibling activity
    // must not answer for the foreground one.
    let component = format!("{}/{}", package, activity);
    let exact_mode = dump
        .lines()
        .any(|line| layer_header(line) && line.contains(component.as_str()));
    let mut in_scope = false;
    let mut scope_lines = 0usize;
    for line in dump.lines() {
        if layer_header(line) {
            in_scope = if exact_mode {
                line.contains(component.as_str())
            } else {
                line.contains(package)
            };
            scope_lines = 0;
            if in_scope && evidence.layers.len() < 32 {
                evidence.layers.push(trim_snippet(line));
            }
            continue;
        }
        if !in_scope {
            continue;
        }
        // A fresh top-level section (display, composition, HWC) ends the layer.
        if !line.trim().is_empty() && !line.starts_with([' ', '\t']) {
            in_scope = false;
            continue;
        }
        scope_lines += 1;
        if scope_lines > 4 {
            in_scope = false;
            continue;
        }
        let Some(value) = protection_marker(line) else {
            continue;
        };
        match (evidence.protected, value) {
            (_, true) => evidence.protected = Some(true),
            (None, false) => evidence.protected = Some(false),
            _ => {}
        }
        if evidence.snippets.len() < 8 {
            evidence.snippets.push(trim_snippet(line));
        }
    }
    evidence
}

// --- PNG metrics -----------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct PixelStats {
    width: u32,
    height: u32,
    black_ratio: f64,
    mean_luminance: f64,
    luminance_stddev: f64,
    unique_colors: u32,
    unique_colors_capped: bool,
    fingerprint: [u8; 16],
}

impl Default for PixelStats {
    fn default() -> Self {
        PixelStats {
            width: 0,
            height: 0,
            black_ratio: 0.0,
            mean_luminance: 0.0,
            luminance_stddev: 0.0,
            unique_colors: 0,
            unique_colors_capped: false,
            fingerprint: [0u8; 16],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct DecodedPng {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

fn be_u32(bytes: &[u8]) -> Option<u32> {
    let head: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(u32::from_be_bytes(head))
}

fn png_channels(color_type: u8) -> Option<usize> {
    match color_type {
        0 => Some(1),
        2 => Some(3),
        3 => Some(1),
        4 => Some(2),
        6 => Some(4),
        _ => None,
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn unfilter_png(data: &[u8], width: u32, height: u32, channels: usize) -> Result<Vec<u8>, String> {
    let stride = (width as usize)
        .checked_mul(channels)
        .ok_or("png row stride overflow")?;
    let rows = height as usize;
    let expected = (stride + 1)
        .checked_mul(rows)
        .ok_or("png image size overflow")?;
    if data.len() < expected {
        return Err(format!(
            "png data truncated: {} bytes, expected {}",
            data.len(),
            expected
        ));
    }
    let mut out = vec![0u8; stride * rows];
    for row in 0..rows {
        let filter = data[row * (stride + 1)];
        let start = row * (stride + 1) + 1;
        let src = &data[start..start + stride];
        let (before, current) = out.split_at_mut(row * stride);
        let prior: Option<&[u8]> = if row == 0 {
            None
        } else {
            Some(&before[(row - 1) * stride..])
        };
        for col in 0..stride {
            let left = if col >= channels {
                current[col - channels]
            } else {
                0
            };
            let up = prior.map(|p| p[col]).unwrap_or(0);
            let up_left = if col >= channels {
                prior.map(|p| p[col - channels]).unwrap_or(0)
            } else {
                0
            };
            current[col] = match filter {
                0 => src[col],
                1 => src[col].wrapping_add(left),
                2 => src[col].wrapping_add(up),
                3 => src[col].wrapping_add(((left as u32 + up as u32) / 2) as u8),
                4 => src[col].wrapping_add(paeth(left, up, up_left)),
                other => return Err(format!("unsupported png filter type {}", other)),
            };
        }
    }
    Ok(out)
}

/// Minimal PNG reader for local screencap files: 8-bit, non-interlaced, colour
/// types 0/2/3/4/6. Chunk CRCs are not verified; the pixels are only measured.
fn decode_png(bytes: &[u8]) -> Result<DecodedPng, String> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 33 || !bytes.starts_with(SIGNATURE) {
        return Err("not a png".to_string());
    }
    let mut offset = SIGNATURE.len();
    let mut header: Option<(u32, u32, u8)> = None;
    let mut palette: Vec<(u8, u8, u8)> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();
    while offset + 8 <= bytes.len() {
        let length = be_u32(&bytes[offset..]).ok_or("png chunk length missing")? as usize;
        let kind = &bytes[offset + 4..offset + 8];
        let data_start = offset + 8;
        let data_end = data_start
            .checked_add(length)
            .ok_or("png chunk length overflow")?;
        if data_end + 4 > bytes.len() {
            return Err("png chunk truncated".to_string());
        }
        let data = &bytes[data_start..data_end];
        match kind {
            b"IHDR" => {
                if data.len() < 13 {
                    return Err("png ihdr truncated".to_string());
                }
                let width = be_u32(data).ok_or("png width missing")?;
                let height = be_u32(&data[4..]).ok_or("png height missing")?;
                let depth = data[8];
                let color_type = data[9];
                if data[10] != 0 || data[11] != 0 {
                    return Err("unsupported png compression or filter method".to_string());
                }
                if data[12] != 0 {
                    return Err("interlaced png is not supported".to_string());
                }
                if depth != 8 {
                    return Err(format!("unsupported png bit depth {}", depth));
                }
                if width == 0 || height == 0 {
                    return Err("png has an empty image".to_string());
                }
                let pixels = u64::from(width) * u64::from(height);
                if pixels > PNG_MAX_PIXELS {
                    return Err(format!("png is too large: {} pixels", pixels));
                }
                if png_channels(color_type).is_none() {
                    return Err(format!("unsupported png colour type {}", color_type));
                }
                header = Some((width, height, color_type));
            }
            b"PLTE" => {
                palette = data
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|chunk| (chunk[0], chunk[1], chunk[2]))
                    .collect();
            }
            b"IDAT" => {
                if idat.len() + data.len() > PNG_MAX_INFLATED_BYTES {
                    return Err("png image data is too large".to_string());
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
        offset = data_end + 4;
    }
    let (width, height, color_type) = header.ok_or("png has no ihdr chunk")?;
    if idat.is_empty() {
        return Err("png has no image data".to_string());
    }
    let channels = png_channels(color_type).ok_or("unsupported png colour type")?;
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat)
        .map_err(|e| format!("png inflate failed: {:?}", e))?;
    let pixels = width as usize * height as usize;
    let stride = (width as usize)
        .checked_mul(channels)
        .ok_or("png row stride overflow")?;
    let expected = (stride + 1)
        .checked_mul(height as usize)
        .ok_or("png image size overflow")?;
    if raw.len() < expected {
        return Err(format!(
            "png pixel data truncated: {} bytes, expected {}",
            raw.len(),
            expected
        ));
    }
    let pixels_raw = unfilter_png(&raw, width, height, channels)?;
    if color_type == 3 && palette.is_empty() {
        return Err("indexed png has no palette".to_string());
    }
    let mut rgb: Vec<u8> = Vec::with_capacity(pixels * 3);
    match color_type {
        0 => {
            for &gray in pixels_raw.iter().take(pixels) {
                rgb.extend_from_slice(&[gray, gray, gray]);
            }
        }
        4 => {
            for chunk in pixels_raw.as_chunks::<2>().0.iter().take(pixels) {
                rgb.extend_from_slice(&[chunk[0], chunk[0], chunk[0]]);
            }
        }
        2 => rgb.extend_from_slice(&pixels_raw[..pixels * 3]),
        6 => {
            for chunk in pixels_raw.as_chunks::<4>().0.iter().take(pixels) {
                rgb.extend_from_slice(&chunk[..3]);
            }
        }
        3 => {
            for &index in pixels_raw.iter().take(pixels) {
                let (red, green, blue) = *palette
                    .get(index as usize)
                    .ok_or("png palette index out of range")?;
                rgb.extend_from_slice(&[red, green, blue]);
            }
        }
        _ => return Err("unsupported png colour type".to_string()),
    }
    Ok(DecodedPng { width, height, rgb })
}

fn pixel_stats(image: &DecodedPng) -> PixelStats {
    let width = image.width as usize;
    let height = image.height as usize;
    let pixels = width * height;
    if pixels == 0 || image.rgb.len() < pixels * 3 {
        return PixelStats {
            width: image.width,
            height: image.height,
            ..PixelStats::default()
        };
    }
    let mut black = 0usize;
    let mut sum = 0f64;
    let mut sum_sq = 0f64;
    let mut colors: HashSet<u32> = HashSet::new();
    let mut capped = false;
    let mut block_sum = [0f64; 16];
    let mut block_count = [0u32; 16];
    for (index, chunk) in image.rgb.as_chunks::<3>().0.iter().enumerate() {
        let (red, green, blue) = (chunk[0], chunk[1], chunk[2]);
        if red <= BLACK_CHANNEL_MAX && green <= BLACK_CHANNEL_MAX && blue <= BLACK_CHANNEL_MAX {
            black += 1;
        }
        let luminance = 0.299 * f64::from(red) + 0.587 * f64::from(green) + 0.114 * f64::from(blue);
        sum += luminance;
        sum_sq += luminance * luminance;
        if colors.len() < UNIQUE_COLOR_LIMIT {
            colors.insert((u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue));
        } else {
            capped = true;
        }
        let x = index % width;
        let y = index / width;
        let block = (y * 4 / height).min(3) * 4 + (x * 4 / width).min(3);
        block_sum[block] += luminance;
        block_count[block] += 1;
    }
    let mean = sum / pixels as f64;
    let variance = (sum_sq / pixels as f64 - mean * mean).max(0.0);
    let mut fingerprint = [0u8; 16];
    for (index, count) in block_count.iter().enumerate() {
        let average = if *count == 0 {
            0.0
        } else {
            block_sum[index] / f64::from(*count)
        };
        fingerprint[index] = (average / 16.0).clamp(0.0, 15.0) as u8;
    }
    PixelStats {
        width: image.width,
        height: image.height,
        black_ratio: black as f64 / pixels as f64,
        mean_luminance: mean,
        luminance_stddev: variance.sqrt(),
        unique_colors: colors.len() as u32,
        unique_colors_capped: capped,
        fingerprint,
    }
}

fn png_stats(bytes: &[u8]) -> Result<PixelStats, String> {
    Ok(pixel_stats(&decode_png(bytes)?))
}

fn fingerprints_change(fingerprints: &[[u8; 16]]) -> bool {
    let Some(first) = fingerprints.first() else {
        return false;
    };
    fingerprints
        .iter()
        .any(|other| other.iter().zip(first).any(|(a, b)| a.abs_diff(*b) > 1))
}

// --- classification --------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct SecurityReport {
    classification: SecurityClass,
    foreground: Option<Foreground>,
    window_secure: TriState,
    surface_protected: TriState,
    activity_snippet: String,
    window_snippets: Vec<String>,
    window_flags: Vec<String>,
    surface_layers: Vec<String>,
    surface_snippets: Vec<String>,
    pixels: Vec<(String, PixelStats)>,
    frames_change: bool,
    controls_visible: bool,
    controls_probed: bool,
    reason: String,
    errors: Vec<String>,
}

impl SecurityReport {
    fn to_json(&self) -> Value {
        let pixels: Vec<Value> = self
            .pixels
            .iter()
            .map(|(label, stats)| {
                json!({
                    "path": label,
                    "width": stats.width,
                    "height": stats.height,
                    "black_ratio": round_to(stats.black_ratio, 4),
                    "mean_luminance": round_to(stats.mean_luminance, 2),
                    "luminance_stddev": round_to(stats.luminance_stddev, 2),
                    "unique_colors": stats.unique_colors,
                    "unique_colors_capped": stats.unique_colors_capped
                })
            })
            .collect();
        json!({
            "classification": self.classification,
            "reason": self.reason,
            "foreground": self.foreground.as_ref().map(|foreground| json!({
                "package": foreground.package,
                "activity": foreground.activity,
                "component": foreground.component,
                "detected_from": foreground.source
            })),
            "window_secure": self.window_secure,
            "surface_protected": self.surface_protected,
            "secure_flag_bit": format!("0x{:08X}", FLAG_SECURE_BIT),
            "frames_analyzed": self.pixels.len(),
            "frames_change": self.frames_change,
            "controls_visible": self.controls_visible,
            "controls_probed": self.controls_probed,
            "pixel_stats": pixels,
            "evidence": {
                "activity": self.activity_snippet,
                "windows": self.window_snippets,
                "window_flags": self.window_flags,
                "surface_layers": self.surface_layers,
                "surface_markers": self.surface_snippets
            },
            "errors": self.errors
        })
    }
}

#[derive(Clone, Debug)]
enum SecurityFrame {
    Path(String),
    Bytes(Vec<u8>),
}

impl SecurityFrame {
    fn label(&self) -> String {
        match self {
            SecurityFrame::Path(path) => path.clone(),
            SecurityFrame::Bytes(bytes) => format!("<live screencap {} bytes>", bytes.len()),
        }
    }
}

struct SecurityInput {
    window_secure: TriState,
    surface_protected: TriState,
    source_invalid: bool,
    frames_black: bool,
    frames_change: bool,
    controls_visible: bool,
}

fn classify_security(input: &SecurityInput) -> (SecurityClass, &'static str) {
    if input.window_secure == TriState::True {
        return (
            SecurityClass::SecureConfirmed,
            "the target window sets FLAG_SECURE (0x00002000)",
        );
    }
    if input.surface_protected == TriState::True {
        return (
            SecurityClass::ProtectedContentIndicated,
            "a secure/protected SurfaceFlinger layer references the foreground package",
        );
    }
    if input.source_invalid {
        return (
            SecurityClass::SourceInaccessible,
            "the capture source returned no usable pixels",
        );
    }
    if input.frames_black {
        if input.window_secure == TriState::False && (input.frames_change || input.controls_visible)
        {
            return (
                SecurityClass::BlackContentLikely,
                "black frames, but the window is not secure and content changes or controls are visible",
            );
        }
        return (
            SecurityClass::BlackUnclassified,
            "all pixels are black and the security metadata is not conclusive",
        );
    }
    (
        SecurityClass::ContentVisible,
        "at least one analyzed frame contains non-black pixels",
    )
}

fn security_frame_paths(
    images: Option<&[String]>,
    frames_dir: Option<&str>,
    limit: usize,
) -> Result<Vec<String>, String> {
    if let Some(images) = images {
        let paths: Vec<String> = images
            .iter()
            .map(|path| path.trim().to_string())
            .filter(|path| !path.is_empty())
            .take(limit)
            .collect();
        if !paths.is_empty() {
            return Ok(paths);
        }
    }
    let Some(dir) = frames_dir.map(str::trim).filter(|dir| !dir.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut paths: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read frames_dir {}: {}", dir, e))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        })
        .map(|path| path.to_string_lossy().to_string())
        .collect();
    paths.sort();
    paths.truncate(limit);
    Ok(paths)
}

impl PhoneHarness {
    fn controls_visible(&self) -> bool {
        if let Ok((_, nodes)) = self.observe_fast_nodes()
            && nodes
                .iter()
                .any(|node| !node.text.trim().is_empty() || node.clickable)
        {
            return true;
        }
        let Ok(xml) = self.dump_xml() else {
            return false;
        };
        if !is_usable_dump_xml(&xml) {
            return false;
        }
        Self::parse_nodes(&xml)
            .iter()
            .any(|node| !node.text.trim().is_empty() || node.clickable)
    }

    fn build_security_report(
        &self,
        frames: &[SecurityFrame],
        source_invalid: Option<String>,
    ) -> SecurityReport {
        let mut errors: Vec<String> = Vec::new();
        let cmds = [
            ("dumpsys activity activities", SECURITY_DUMP_LIMIT),
            ("dumpsys window windows", SECURITY_DUMP_LIMIT),
            ("dumpsys SurfaceFlinger --list", SECURITY_DUMP_LIMIT),
            ("dumpsys SurfaceFlinger", SURFACE_DUMP_LIMIT),
        ];
        let raw_cmds: Vec<&str> = cmds.iter().map(|(c, _)| *c).collect();
        let mut outputs: Vec<String> = match self.shell_parallel(&raw_cmds, Duration::from_secs(15))
        {
            Ok(batch) => batch
                .into_iter()
                .zip(cmds.iter())
                .map(|(res, (cmd, limit))| match res {
                    Ok(out) if out.exit_code == 0 || !out.stdout.is_empty() => {
                        let text = out.combined_trimmed();
                        if text.len() > *limit {
                            text.chars().take(*limit).collect()
                        } else {
                            text
                        }
                    }
                    Ok(out) => {
                        errors.push(format!("{} failed: exit {}", cmd, out.exit_code));
                        String::new()
                    }
                    Err(error) => {
                        errors.push(format!("{} failed: {}", cmd, error));
                        String::new()
                    }
                })
                .collect(),
            Err(error) => {
                errors.push(format!("parallel security dumps failed: {}", error));
                vec![String::new(); cmds.len()]
            }
        };
        let flinger_dump = outputs.pop().unwrap_or_default();
        let layer_list = outputs.pop().unwrap_or_default();
        let window_dump = outputs.pop().unwrap_or_default();
        let activity_dump = outputs.pop().unwrap_or_default();

        let foreground = parse_foreground_activity(&activity_dump)
            .or_else(|| parse_foreground_activity(&window_dump));
        let windows = parse_windows(&window_dump);
        let window_secure = window_secure_state(foreground.as_ref(), &windows);
        let surface = foreground
            .as_ref()
            .map(|foreground| {
                surface_protection(
                    &layer_list,
                    &flinger_dump,
                    &foreground.package,
                    &foreground.activity,
                )
            })
            .unwrap_or_default();
        let surface_protected = match surface.protected {
            Some(true) => TriState::True,
            Some(false) => TriState::False,
            None => TriState::Unknown,
        };

        let mut pixels: Vec<(String, PixelStats)> = Vec::new();
        let mut fingerprints: Vec<[u8; 16]> = Vec::new();
        for frame in frames {
            let bytes = match frame {
                SecurityFrame::Path(path) => std::fs::read(path).map_err(|e| e.to_string()),
                SecurityFrame::Bytes(bytes) => Ok(bytes.clone()),
            };
            match bytes {
                Ok(bytes) => match png_stats(&bytes) {
                    Ok(stats) => {
                        fingerprints.push(stats.fingerprint);
                        pixels.push((frame.label(), stats));
                    }
                    Err(error) => errors.push(format!("{}: {}", frame.label(), error)),
                },
                Err(error) => errors.push(format!("{}: {}", frame.label(), error)),
            }
        }
        let frames_black = !pixels.is_empty()
            && pixels
                .iter()
                .all(|(_, stats)| stats.black_ratio >= BLACK_FRAME_MIN_RATIO);
        let frames_change = fingerprints_change(&fingerprints);
        let mut controls_probed = false;
        let mut controls_visible = false;
        if frames_black && !frames_change && window_secure == TriState::False {
            controls_probed = true;
            controls_visible = self.controls_visible();
        }
        let source_invalid = match source_invalid {
            Some(reason) => Some(reason),
            None if pixels.is_empty() => Some("no frame could be decoded".to_string()),
            None => None,
        };
        let (classification, reason) = classify_security(&SecurityInput {
            window_secure,
            surface_protected,
            source_invalid: source_invalid.is_some(),
            frames_black,
            frames_change,
            controls_visible,
        });
        let matched = foreground
            .as_ref()
            .map(|foreground| matching_windows(foreground, &windows))
            .unwrap_or_default();
        let mut window_snippets: Vec<String> = Vec::new();
        let mut window_flags: Vec<String> = Vec::new();
        for window in matched.iter().take(3) {
            window_snippets.push(window.header.clone());
            if let Some(line) = window.flags_line.as_ref() {
                window_snippets.push(line.clone());
            }
            if let Some(flags) = window.flags_raw.as_ref() {
                window_flags.push(flags.clone());
            }
        }
        if let Some(reason) = source_invalid {
            errors.push(reason);
        }
        SecurityReport {
            classification,
            activity_snippet: foreground
                .as_ref()
                .map(|foreground| foreground.line.clone())
                .unwrap_or_default(),
            foreground,
            window_secure,
            surface_protected,
            window_snippets,
            window_flags,
            surface_layers: surface.layers,
            surface_snippets: surface.snippets,
            pixels,
            frames_change,
            controls_visible,
            controls_probed,
            reason: reason.to_string(),
            errors,
        }
    }
}

const OCR_INSTALL_HINT: &str = "Install Tesseract OCR locally (Windows: winget install --id UB.Mannheim.TesseractOCR, macOS: brew install tesseract, Debian/Ubuntu: apt install tesseract-ocr), or set PHONE_HARNESS_TESSERACT to a tesseract binary path.";

#[derive(Debug)]
enum OcrError {
    Unsupported { reason: String },
    Failed { reason: String },
}

impl OcrError {
    fn to_json(&self) -> Value {
        match self {
            OcrError::Unsupported { reason } => json!({
                "status": "error",
                "error": "unsupported",
                "capability": "ocr",
                "engine": "tesseract",
                "message": format!("OCR unavailable: {}", reason),
                "install_hint": OCR_INSTALL_HINT
            }),
            OcrError::Failed { reason } => json!({
                "status": "error",
                "error": "failed",
                "capability": "ocr",
                "engine": "tesseract",
                "message": reason
            }),
        }
    }
}

#[derive(Debug, Clone)]
struct OcrBox {
    text: String,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    confidence: i32,
}

fn tesseract_bin() -> String {
    if let Ok(value) = std::env::var("PHONE_HARNESS_TESSERACT") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    "tesseract".to_string()
}

fn probe_tesseract(bin: &str) -> bool {
    new_command(bin)
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn detect_tesseract() -> Option<String> {
    if let Ok(explicit) = std::env::var("PHONE_HARNESS_TESSERACT") {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            return probe_tesseract(explicit).then(|| explicit.to_string());
        }
    }
    static DETECTED: OnceLock<Option<String>> = OnceLock::new();
    DETECTED
        .get_or_init(|| {
            let mut candidates = vec!["tesseract".to_string()];
            #[cfg(windows)]
            {
                candidates.push(r"C:\Program Files\Tesseract-OCR\tesseract.exe".to_string());
                candidates.push(r"C:\Program Files (x86)\Tesseract-OCR\tesseract.exe".to_string());
                if let Ok(local) = std::env::var("LOCALAPPDATA") {
                    candidates.push(format!(r"{}\Programs\Tesseract-OCR\tesseract.exe", local));
                }
            }
            #[cfg(not(windows))]
            {
                candidates.push("/usr/bin/tesseract".to_string());
                candidates.push("/usr/local/bin/tesseract".to_string());
                candidates.push("/opt/homebrew/bin/tesseract".to_string());
            }
            candidates.into_iter().find(|cand| probe_tesseract(cand))
        })
        .clone()
}

fn ocr_gate(detected: Option<String>) -> Result<String, OcrError> {
    detected.ok_or_else(|| OcrError::Unsupported {
        reason: format!(
            "tesseract binary '{}' is not installed or not runnable",
            tesseract_bin()
        ),
    })
}

fn tesseract_tsv_args(image_path: &str, output_base: &str, lang: &str) -> Vec<String> {
    vec![
        image_path.to_string(),
        output_base.to_string(),
        "-l".to_string(),
        lang.to_string(),
        "--psm".to_string(),
        "11".to_string(),
        "tsv".to_string(),
    ]
}

fn parse_tesseract_tsv(tsv: &str, min_confidence: i32) -> Vec<OcrBox> {
    let mut boxes = Vec::new();
    for line in tsv.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        // Word rows are level 5; the header and block/line rows are not boxes.
        if cols.len() < 12 || cols[0].trim() != "5" {
            continue;
        }
        let confidence = match cols[10].trim().parse::<i32>() {
            Ok(value) => value,
            Err(_) => continue,
        };
        let text = cols[11].trim();
        if text.is_empty() || confidence < min_confidence {
            continue;
        }
        boxes.push(OcrBox {
            text: text.to_string(),
            left: cols[6].trim().parse::<i32>().unwrap_or(0),
            top: cols[7].trim().parse::<i32>().unwrap_or(0),
            width: cols[8].trim().parse::<i32>().unwrap_or(0),
            height: cols[9].trim().parse::<i32>().unwrap_or(0),
            confidence,
        });
    }
    boxes
}

fn ocr_boxes_to_json(boxes: &[OcrBox]) -> Vec<Value> {
    boxes
        .iter()
        .map(|b| {
            json!({
                "text": b.text,
                "left": b.left,
                "top": b.top,
                "width": b.width,
                "height": b.height,
                "bounds": [b.left, b.top, b.left + b.width, b.top + b.height],
                "confidence": b.confidence
            })
        })
        .collect()
}

// ---- Cloud device lifecycle surface -------------------------------------
// The hosted API transport is intentionally isolated in `cloud_call` so a real
// backend can be wired later without touching the tool definitions or response
// mapping. Until then every configured call returns `unavailable`, never a
// fabricated success.

const CLOUD_URL_ENV: &str = "PHONE_HARNESS_CLOUD_URL";
const CLOUD_KEY_ENV: &str = "PHONE_HARNESS_CLOUD_KEY";

#[derive(Clone, Debug, PartialEq, Eq)]
struct CloudConfig {
    url: String,
    key: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CloudConfigError {
    Missing(Vec<&'static str>),
    Invalid(String),
}

/// Parse cloud settings from raw values. Pure so config handling can be tested
/// without touching process-wide environment variables.
fn parse_cloud_config(
    url: Option<&str>,
    key: Option<&str>,
) -> Result<CloudConfig, CloudConfigError> {
    let mut missing = Vec::new();
    let url = match url.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => value,
        None => {
            missing.push(CLOUD_URL_ENV);
            ""
        }
    };
    let key = match key.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => value,
        None => {
            missing.push(CLOUD_KEY_ENV);
            ""
        }
    };
    if !missing.is_empty() {
        return Err(CloudConfigError::Missing(missing));
    }
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(CloudConfigError::Invalid(format!(
            "{} must start with http:// or https://",
            CLOUD_URL_ENV
        )));
    }
    Ok(CloudConfig {
        url: url.to_string(),
        key: key.to_string(),
    })
}

fn cloud_config_from_env() -> Result<CloudConfig, CloudConfigError> {
    let url = std::env::var(CLOUD_URL_ENV).ok();
    let key = std::env::var(CLOUD_KEY_ENV).ok();
    parse_cloud_config(url.as_deref(), key.as_deref())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloudAction {
    Status,
    Start,
    Stop,
}

impl CloudAction {
    fn name(self) -> &'static str {
        match self {
            CloudAction::Status => "status",
            CloudAction::Start => "start",
            CloudAction::Stop => "stop",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            CloudAction::Status => "query",
            CloudAction::Start => "start",
            CloudAction::Stop => "stop",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CloudResponse {
    status: &'static str,
    configured: bool,
    action: &'static str,
    message: String,
    missing: Vec<String>,
}

impl CloudResponse {
    fn to_value(&self) -> Value {
        json!({
            "status": self.status,
            "configured": self.configured,
            "action": self.action,
            "message": self.message,
            "missing": self.missing,
        })
    }

    fn to_json(&self) -> String {
        self.to_value().to_string()
    }

    fn not_configured(action: CloudAction, missing: &[&'static str]) -> Self {
        let names: Vec<String> = missing.iter().map(|name| (*name).to_string()).collect();
        Self {
            status: "not_configured",
            configured: false,
            action: action.name(),
            message: format!(
                "cloud lifecycle not configured; set {}",
                names.join(" and ")
            ),
            missing: names,
        }
    }

    fn invalid_config(action: CloudAction, reason: &str) -> Self {
        Self {
            status: "invalid_config",
            configured: false,
            action: action.name(),
            message: format!("cloud lifecycle config invalid: {}", reason),
            missing: Vec::new(),
        }
    }

    fn backend_not_wired(action: CloudAction) -> Self {
        Self {
            status: "unavailable",
            configured: true,
            action: action.name(),
            message: format!(
                "cloud backend transport is not wired; cannot {} a cloud device",
                action.verb()
            ),
            missing: Vec::new(),
        }
    }
}

/// Single seam for the future hosted API. A real implementation would issue an
/// authenticated HTTP request using `config.url` + `config.key` and map the
/// remote reply into a `CloudResponse`. Until then it returns `unavailable` so
/// no tool can report success without a backend.
fn cloud_call(action: CloudAction, _config: &CloudConfig) -> CloudResponse {
    CloudResponse::backend_not_wired(action)
}

fn handle_cloud_action(action: CloudAction) -> String {
    match cloud_config_from_env() {
        Ok(config) => cloud_call(action, &config).to_json(),
        Err(CloudConfigError::Missing(names)) => {
            CloudResponse::not_configured(action, &names).to_json()
        }
        Err(CloudConfigError::Invalid(reason)) => {
            CloudResponse::invalid_config(action, &reason).to_json()
        }
    }
}

#[rmcp::tool_handler(name = "phone-harness-rust")]
impl rmcp::ServerHandler for PhoneHarness {}

#[tool_router]
impl PhoneHarness {
    #[tool(
        description = "Check the selected ADB device. When is_connected is false, read connection_error for recovery steps. Hardware metadata is only returned for a reachable device."
    )]
    async fn phone_health_check(&self) -> String {
        let mut health = self.device_health().unwrap_or_else(|reason| {
            let selected = self.current_serial();
            json!({
                "device_id": if selected.is_empty() { "unspecified" } else { &selected },
                "is_connected": false,
                "connection_error": format!(
                    "{reason}. Run adb devices -l and verify the intended device is connected, authorized and matches any configured serial."
                )
            })
        });
        health["platform"] = json!("android");
        health["version"] = json!(PHONE_HARNESS_VERSION);
        health["transport"] = json!("native_adb_tcp");
        health["transport_stats"] = self.inner.adb_client.stats.snapshot();
        health["tesseract_available"] = json!(detect_tesseract().is_some());
        health["capabilities"] = json!([
            "native_adb_tcp",
            "persistent_shell_pool",
            "parallel_shell",
            "native_adb_sync",
            "fast_view_hierarchy",
            "uiautomator_dump",
            "dom_diff",
            "pure_rust_som_overlay",
            "fast_screencap",
            "adb_input",
            "ocr_tesseract"
        ]);
        ok_result(health)
    }

    #[tool(description = "Observe the current phone screen and return a compact indexed DOM")]
    async fn phone_observe(&self, Parameters(params): Parameters<ObserveParams>) -> String {
        let mode = params.mode.as_deref().unwrap_or("uiautomator");
        match self.observe_core(
            mode,
            params.filter_interactive_only,
            params.include_resource_ids,
            params.diff_only,
            params.include_raw_image,
            params.include_som_image,
            params.max_width,
            params.ocr_fallback,
        ) {
            Ok(payload) => ok_result(payload),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Tap an element by index, text, resource_id, or coordinates")]
    async fn phone_tap(&self, Parameters(params): Parameters<TapParams>) -> String {
        if let Err(e) = self.gate_input("tap") {
            return error_result(&e);
        }
        let target = self.resolve_target_ex(
            params.index,
            params.text.clone(),
            params.resource_id.clone(),
            params.x,
            params.y,
            params.observation_generation,
        );
        let (px, py) = match target {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let start = Instant::now();
        match self.shell(&format!("input tap {} {}", px, py)) {
            Ok(_) => {
                let lat = start.elapsed().as_millis() as u64;
                self.record_action_detail(
                    "tap",
                    lat,
                    json!({
                        "x": px,
                        "y": py,
                        "index": params.index,
                        "text": params.text,
                        "resource_id": params.resource_id
                    }),
                );
                if let Some(wait) = params.wait_after_ms
                    && wait > 0
                {
                    tokio::time::sleep(Duration::from_millis(wait.min(10_000))).await;
                }
                let mut res = json!({"action": "tap", "x": px, "y": py, "latency_ms": lat});
                if params.observe_after {
                    let mode = params.observe_mode.as_deref().unwrap_or("auto");
                    match self.observe_core(
                        mode,
                        true,
                        false,
                        params.diff_only,
                        false,
                        false,
                        None,
                        false,
                    ) {
                        Ok(obs) => res["observation"] = obs,
                        Err(e) => res["observation_error"] = json!(e),
                    }
                }
                ok_result(res)
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Type text into a focused, indexed, text-matched, or resource_id field")]
    async fn phone_type(&self, Parameters(params): Parameters<TypeParams>) -> String {
        if let Err(e) = self.gate_input("type") {
            return error_result(&e);
        }
        let start = Instant::now();
        let mut tapped: Option<(i32, i32)> = None;
        if params.index.is_some() || params.text_target.is_some() || params.resource_id.is_some() {
            match self.resolve_target_ex(
                params.index,
                params.text_target.clone(),
                params.resource_id.clone(),
                None,
                None,
                params.observation_generation,
            ) {
                Ok((px, py)) => {
                    if let Err(e) = self.shell(&format!("input tap {} {}", px, py)) {
                        return error_result(&format!("failed to tap input target: {}", e));
                    }
                    tapped = Some((px, py));
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
                Err(e) => return error_result(&e),
            }
        }
        if params.clear_existing {
            let clears = "67 ".repeat(24);
            let _ = self.shell(&format!(
                "input keycombination 113 29 2>/dev/null; input keyevent 67 123 {}",
                clears
            ));
        }
        let ascii_safe = !params.text.is_empty()
            && params.text.chars().all(|c| {
                c.is_ascii_alphanumeric() || c.is_ascii_whitespace() || ".,!?-_@:/".contains(c)
            });
        let result = if params.text.is_empty() {
            Ok(String::new())
        } else if ascii_safe {
            let escaped = params
                .text
                .replace('\\', "\\\\")
                .replace(' ', "%s")
                .replace('\'', "\\'");
            self.shell(&format!("input text {}", shell_quote(&escaped)))
        } else {
            self.shell(&format!("cmd clipboard set {}", shell_quote(&params.text)))
                .and_then(|_| self.shell("input keyevent 279"))
        };
        if let Err(e) = result {
            return error_result(&e);
        }
        if params.press_enter {
            let _ = self.shell("input keyevent 66");
        }
        if params.hide_keyboard {
            let _ = self.shell("input keyevent 111");
        }
        let lat = start.elapsed().as_millis() as u64;
        self.record_action_detail(
            "type",
            lat,
            json!({
                "text": params.text,
                "tapped": tapped,
                "press_enter": params.press_enter
            }),
        );
        let mut res = json!({
            "action": "type",
            "chars": params.text.chars().count(),
            "tapped": tapped,
            "latency_ms": lat
        });
        if params.observe_after {
            tokio::time::sleep(Duration::from_millis(150)).await;
            match self.observe_core("auto", true, false, false, false, false, None, false) {
                Ok(obs) => res["observation"] = obs,
                Err(e) => res["observation_error"] = json!(e),
            }
        }
        ok_result(res)
    }

    #[tool(description = "Swipe directionally or by coordinates")]
    async fn phone_swipe(&self, Parameters(params): Parameters<SwipeParams>) -> String {
        if let Err(e) = self.gate_input("swipe") {
            return error_result(&e);
        }
        let (width, height) = self.screen_size();
        let distance = match params.distance.as_deref() {
            Some("short") => 300,
            Some("long") => 1000,
            _ => 600,
        };
        let (sx, sy, ex, ey) = if let (Some(a), Some(b), Some(c), Some(d)) =
            (params.start_x, params.start_y, params.end_x, params.end_y)
        {
            (a, b, c, d)
        } else {
            let cx = width / 2;
            match params.direction.as_deref().unwrap_or("up") {
                "down" => (cx, height / 3, cx, height / 3 + distance),
                "left" => (
                    width * 3 / 4,
                    height / 2,
                    width * 3 / 4 - distance,
                    height / 2,
                ),
                "right" => (width / 4, height / 2, width / 4 + distance, height / 2),
                _ => (cx, height * 2 / 3, cx, height * 2 / 3 - distance),
            }
        };
        let start = Instant::now();
        match self.shell(&format!(
            "input swipe {} {} {} {} {}",
            sx, sy, ex, ey, params.duration_ms
        )) {
            Ok(_) => {
                let lat = start.elapsed().as_millis() as u64;
                self.record_action_detail(
                    "swipe",
                    lat,
                    json!({"from": [sx, sy], "to": [ex, ey], "duration_ms": params.duration_ms}),
                );
                ok_result(
                    json!({"action": "swipe", "from": [sx, sy], "to": [ex, ey], "latency_ms": lat}),
                )
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Press a system key such as HOME, BACK, ENTER, VOLUME_UP, or numeric keycode"
    )]
    async fn phone_press_key(&self, Parameters(params): Parameters<KeyParams>) -> String {
        let code = match key_code(&params.key) {
            Some(code) => code,
            None => return error_result(&format!("unsupported key: {}", params.key)),
        };
        if !matches!(code, 26 | 223 | 224)
            && let Err(e) = self.gate_input("press")
        {
            return error_result(&e);
        }
        let repeat = params.repeat.unwrap_or(1).clamp(1, 20) as usize;
        let codes = std::iter::repeat_n(code.to_string(), repeat)
            .collect::<Vec<_>>()
            .join(" ");
        let start = Instant::now();
        match self.shell(&format!("input keyevent {}", codes)) {
            Ok(_) => {
                if matches!(code, 26 | 223 | 224)
                    && let Ok(serial) = self.resolve_serial()
                {
                    self.inner.adb_client.invalidate_screen_state(&serial);
                }
                let lat = start.elapsed().as_millis() as u64;
                self.record_action_detail(
                    "press_key",
                    lat,
                    json!({"key": params.key, "keycode": code, "repeat": repeat}),
                );
                ok_result(json!({
                    "action": "press_key",
                    "key": params.key,
                    "keycode": code,
                    "repeat": repeat,
                    "latency_ms": lat
                }))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Wake the screen with keyevent 224 and report whether the device is still locked"
    )]
    async fn phone_wake(&self) -> String {
        if let Err(e) = self.shell("input keyevent 224") {
            return error_result(&format!("wake keyevent failed: {}", e));
        }
        if let Ok(serial) = self.resolve_serial() {
            self.inner.adb_client.invalidate_screen_state(&serial);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let state = self.screen_state();
        ok_result(json!({
            "action": "wake",
            "keyevent": 224,
            "awake": state.awake,
            "locked": state.locked,
            "still_locked": state.locked,
        }))
    }

    #[tool(
        description = "Launch an Android app by package identifier or friendly app name (e.g. 'chrome', 'settings')"
    )]
    async fn phone_open_app(&self, Parameters(params): Parameters<OpenAppParams>) -> String {
        let start = Instant::now();
        let all_pkgs = self.installed_packages(true).unwrap_or_default();
        let (resolved, suggestions) = parsers::resolve_app_package(&params.app_name, &all_pkgs);
        let package = match resolved {
            Some(pkg) => pkg,
            None => {
                return json!({
                    "status": "error",
                    "message": format!("could not resolve app '{}'", params.app_name),
                    "suggestions": suggestions
                })
                .to_string();
            }
        };
        if params.stop_existing {
            let _ = self.shell(&format!("am force-stop {}", shell_quote(&package)));
        }
        let launch = self.shell(&format!(
            "monkey -p {} -c android.intent.category.LAUNCHER 1",
            shell_quote(&package)
        ));
        let launch = match launch {
            Ok(out) if !out.contains("No activities found") => Ok(out),
            _ => {
                let comp = self
                    .shell(&format!(
                        "cmd package resolve-activity --brief {}",
                        shell_quote(&package)
                    ))
                    .ok()
                    .and_then(|txt| {
                        txt.lines()
                            .map(str::trim)
                            .rev()
                            .find(|l| {
                                l.contains('/') && !l.starts_with("priority=") && !l.contains(' ')
                            })
                            .map(str::to_string)
                    });
                match comp {
                    Some(c) => self.shell(&format!("am start -n {}", shell_quote(&c))),
                    None => Err(format!("failed to launch package '{}'", package)),
                }
            }
        };
        match launch {
            Ok(_) => {
                let mut foreground = String::new();
                if let Some(wait_ms) = params.wait_ready_ms
                    && wait_ms > 0
                {
                    let deadline = Instant::now() + Duration::from_millis(wait_ms.min(15_000));
                    loop {
                        foreground = self.foreground_package();
                        if foreground.eq_ignore_ascii_case(&package) || Instant::now() >= deadline {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                }
                let lat = start.elapsed().as_millis() as u64;
                self.record_action_detail("open_app", lat, json!({"package": package}));
                let mut res = json!({
                    "action": "open_app",
                    "requested": params.app_name,
                    "package": package,
                    "latency_ms": lat
                });
                if !foreground.is_empty() {
                    res["foreground_app"] = json!(foreground);
                }
                if params.observe_after {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    match self.observe_core("auto", true, false, false, false, false, None, false) {
                        Ok(obs) => res["observation"] = obs,
                        Err(e) => res["observation_error"] = json!(e),
                    }
                }
                ok_result(res)
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Deterministically check text and foreground-package conditions")]
    async fn phone_assert_state(&self, Parameters(params): Parameters<AssertParams>) -> String {
        let xml = match self.dump_xml() {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let nodes = Self::parse_nodes(&xml);
        let screen: String = nodes
            .iter()
            .map(|n| format!("{} {}", n.text, n.desc))
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let mut failures = Vec::new();
        if let Some(items) = &params.assert_text_present {
            for item in items {
                if !screen.contains(&item.to_lowercase()) {
                    failures.push(format!("text not present: {}", item));
                }
            }
        }
        if let Some(items) = &params.assert_text_absent {
            for item in items {
                if screen.contains(&item.to_lowercase()) {
                    failures.push(format!("text unexpectedly present: {}", item));
                }
            }
        }
        if let Some(pkg) = &params.assert_app_package {
            let actual = self.foreground_package();
            if &actual != pkg {
                failures.push(format!("expected package {}, got {}", pkg, actual));
            }
        }
        ok_result(json!({"passed": failures.is_empty(), "failures": failures}))
    }

    #[tool(
        description = "Poll locally until text, resource_id, or app conditions pass or time out"
    )]
    async fn phone_wait_for(&self, Parameters(params): Parameters<WaitParams>) -> String {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(params.timeout_ms.max(0) as u64);
        let mut polls = 0u32;
        loop {
            polls += 1;
            let (pkg_from_fast, nodes) = if params.fast_mode {
                match self.observe_fast_nodes() {
                    Ok((pkg, els)) if !els.is_empty() => (pkg, els),
                    _ => {
                        let xml = self.dump_xml().unwrap_or_default();
                        (String::new(), Self::parse_nodes(&xml))
                    }
                }
            } else {
                let xml = self.dump_xml().unwrap_or_default();
                (String::new(), Self::parse_nodes(&xml))
            };
            let screen: String = nodes
                .iter()
                .map(|n| format!("{} {}", n.text, n.desc))
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            let mut passed = true;
            if let Some(items) = &params.text_present {
                for item in items {
                    if !screen.contains(&item.to_lowercase()) {
                        passed = false;
                    }
                }
            }
            if let Some(items) = &params.text_absent {
                for item in items {
                    if screen.contains(&item.to_lowercase()) {
                        passed = false;
                    }
                }
            }
            if let Some(rid) = &params.resource_id
                && !rid.trim().is_empty()
            {
                let needle = rid.trim().to_ascii_lowercase();
                if !nodes
                    .iter()
                    .any(|n| n.resource_id.to_ascii_lowercase().contains(&needle))
                {
                    passed = false;
                }
            }
            if let Some(pkg) = &params.app_package {
                let actual = if !pkg_from_fast.is_empty() {
                    pkg_from_fast
                } else {
                    self.foreground_package()
                };
                if actual != *pkg {
                    passed = false;
                }
            }
            if passed {
                return ok_result(json!({
                    "met": true,
                    "polls": polls,
                    "fast_mode": params.fast_mode,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            if Instant::now() >= deadline {
                return ok_result(json!({
                    "met": false,
                    "polls": polls,
                    "fast_mode": params.fast_mode,
                    "timeout_ms": params.timeout_ms,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            tokio::time::sleep(Duration::from_millis(params.poll_interval_ms.max(1) as u64)).await;
        }
    }

    #[tool(description = "Scroll with bounded steps until text or app conditions match")]
    async fn phone_scroll_until(
        &self,
        Parameters(params): Parameters<ScrollUntilParams>,
    ) -> String {
        let condition = ScrollCondition {
            text_present: normalize_terms(params.text_present),
            text_absent: normalize_terms(params.text_absent),
            app_package: params.app_package.map(|p| p.trim().to_string()),
        };
        let direction = scroll_direction(&params.direction);
        let distance = scroll_distance(params.distance);
        let duration_ms = params.duration_ms.clamp(0, 5000);
        let max_scrolls = bounded_scrolls(params.max_scrolls);
        let timeout = bounded_timeout(params.timeout_ms);
        let poll = bounded_poll(params.poll_interval_ms);
        let started = Instant::now();
        let mut scrolls = 0u32;
        loop {
            let observation = match self.observe_fields().await {
                Ok(value) => value,
                Err(e) => return error_result(&e),
            };
            if condition.matches(&observation.dom, &observation.package) {
                return ok_result(json!({
                    "met": true,
                    "scrolls": scrolls,
                    "foreground_app": observation.package,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            if let Some(reason) =
                scroll_stop_reason(scrolls, max_scrolls, started.elapsed(), timeout, 0, None)
            {
                return ok_result(json!({
                    "met": false,
                    "reason": reason,
                    "scrolls": scrolls,
                    "timeout_ms": timeout.as_millis() as u64
                }));
            }
            if let Err(e) = self
                .swipe_for_scroll(direction, distance.clone(), duration_ms)
                .await
            {
                return error_result(&e);
            }
            scrolls += 1;
            tokio::time::sleep(poll).await;
        }
    }

    #[tool(description = "Collect visible text across bounded scrolls with a stop condition")]
    async fn phone_scroll_collect(
        &self,
        Parameters(params): Parameters<ScrollCollectParams>,
    ) -> String {
        let stop = ScrollCondition {
            text_present: normalize_terms(params.stop_text_present),
            text_absent: normalize_terms(params.stop_text_absent),
            app_package: params.app_package.map(|p| p.trim().to_string()),
        };
        let direction = scroll_direction(&params.direction);
        let distance = scroll_distance(params.distance);
        let duration_ms = params.duration_ms.clamp(0, 5000);
        let max_scrolls = bounded_scrolls(params.max_scrolls);
        let max_items = bounded_items(params.max_items);
        let timeout = bounded_timeout(params.timeout_ms);
        let poll = bounded_poll(params.poll_interval_ms);
        let started = Instant::now();
        let mut scrolls = 0u32;
        let mut collected: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            let observation = match self.observe_fields().await {
                Ok(value) => value,
                Err(e) => return error_result(&e),
            };
            for label in labels_from_dom(&observation.dom) {
                if seen.insert(label.to_lowercase()) {
                    collected.push(label);
                }
            }
            let reason = if stop.matches(&observation.dom, &observation.package) {
                Some("condition")
            } else {
                scroll_stop_reason(
                    scrolls,
                    max_scrolls,
                    started.elapsed(),
                    timeout,
                    collected.len(),
                    Some(max_items),
                )
            };
            if let Some(reason) = reason {
                return ok_result(json!({
                    "items": collected,
                    "count": collected.len(),
                    "scrolls": scrolls,
                    "reason": reason,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            if let Err(e) = self
                .swipe_for_scroll(direction, distance.clone(), duration_ms)
                .await
            {
                return error_result(&e);
            }
            scrolls += 1;
            tokio::time::sleep(poll).await;
        }
    }

    #[tool(description = "Read text from the device system clipboard")]
    async fn phone_get_clipboard(&self) -> String {
        match self.shell("cmd clipboard get") {
            Ok(text) => ok_result(json!({"text": text})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Open an HTTP or HTTPS URL in the default browser")]
    async fn phone_open_url(&self, Parameters(params): Parameters<OpenUrlParams>) -> String {
        if !params.url.starts_with("http://") && !params.url.starts_with("https://") {
            return error_result("url must start with http:// or https://");
        }
        let start = Instant::now();
        let result = self.shell(&format!(
            "am start -a android.intent.action.VIEW -d {}",
            shell_quote(&params.url)
        ));
        self.record_action("open_url", start.elapsed().as_millis() as u64);
        match result {
            Ok(_) => ok_result(
                json!({"action": "open_url", "foreground_app": self.foreground_package()}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Open a specific Android settings section")]
    async fn phone_open_settings(
        &self,
        Parameters(params): Parameters<OpenSettingsParams>,
    ) -> String {
        let action = match params.section.to_lowercase().as_str() {
            "wifi" | "wi-fi" => "android.settings.WIFI_SETTINGS",
            "bluetooth" => "android.settings.BLUETOOTH_SETTINGS",
            "apps" => "android.settings.APPLICATION_SETTINGS",
            "display" => "android.settings.DISPLAY_SETTINGS",
            "battery" => "android.settings.BATTERY_SAVER_SETTINGS",
            _ => "android.settings.SETTINGS",
        };
        let start = Instant::now();
        let result = self.shell(&format!("am start -a {}", action));
        self.record_action("open_settings", start.elapsed().as_millis() as u64);
        match result {
            Ok(_) => ok_result(
                json!({"action": format!("open_settings({})", params.section), "foreground_app": self.foreground_package()}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Set device clipboard text for fast unicode pasting")]
    async fn phone_set_clipboard(&self, Parameters(params): Parameters<TextOnlyParams>) -> String {
        match self.shell(&format!("cmd clipboard set {}", shell_quote(&params.text))) {
            Ok(_) => ok_result(json!({"clipboard_set": true})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Run a raw ADB shell command on the connected device")]
    async fn phone_shell(&self, Parameters(params): Parameters<ShellParams>) -> String {
        let start = Instant::now();
        let out_res = if let Some(ms) = params.timeout_ms {
            self.shell_v2_raw(
                &params.command,
                Duration::from_millis(ms.clamp(500, 120_000)),
            )
        } else if params.allow_nonzero {
            self.shell_v2_raw(&params.command, Duration::from_secs(20))
        } else {
            self.shell_raw(&params.command)
        };
        let lat = start.elapsed().as_millis() as u64;
        self.record_action("shell", lat);
        match out_res {
            Ok(out) => {
                if out.exit_code != 0 && !params.allow_nonzero {
                    let msg = out.combined_trimmed();
                    return error_result(if msg.is_empty() {
                        "shell command exited non-zero"
                    } else {
                        &msg
                    });
                }
                let mut combined = out.combined_trimmed();
                let mut truncated = false;
                if let Some(cap) = params.max_output_chars
                    && cap > 0
                    && combined.chars().count() > cap
                {
                    combined = combined.chars().take(cap).collect();
                    truncated = true;
                }
                ok_result(json!({
                    "command": params.command,
                    "output": combined,
                    "stderr": out.stderr.trim_end(),
                    "exit_code": out.exit_code,
                    "via_persistent": out.via_persistent,
                    "truncated": truncated,
                    "latency_ms": lat
                }))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Get or set an Android system setting (settings get/put)")]
    async fn phone_setting(&self, Parameters(params): Parameters<SettingParams>) -> String {
        let was_set = params.value.is_some();
        let command = match params.value {
            Some(value) => format!(
                "settings put {} {} {}",
                shell_quote(&params.namespace),
                shell_quote(&params.key),
                shell_quote(&value)
            ),
            None => format!(
                "settings get {} {}",
                shell_quote(&params.namespace),
                shell_quote(&params.key)
            ),
        };
        match self.shell(&command) {
            Ok(out) => ok_result(
                json!({"namespace": params.namespace, "key": params.key, "value": out, "set": was_set}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Launch an Android activity by action, URI, or component")]
    async fn phone_launch_activity(
        &self,
        Parameters(params): Parameters<ActivityParams>,
    ) -> String {
        if params.action.is_empty() && params.component.is_none() {
            return error_result("action or component is required");
        }
        let mut command = String::from("am start");
        if !params.action.is_empty() {
            command.push_str(" -a ");
            command.push_str(&shell_quote(&params.action));
        }
        if let Some(uri) = &params.uri {
            command.push_str(" -d ");
            command.push_str(&shell_quote(uri));
        }
        if let Some(component) = &params.component {
            command.push_str(" -n ");
            command.push_str(&shell_quote(component));
        }
        let start = Instant::now();
        let result = self.shell(&command);
        self.record_action("launch_activity", start.elapsed().as_millis() as u64);
        match result {
            Ok(out) => ok_result(
                json!({"action": "launch_activity", "foreground_app": self.foreground_package(), "output": out}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Read recent SMS messages from the inbox with multi-line body and OTP/amount extraction"
    )]
    async fn phone_get_sms(&self, Parameters(params): Parameters<SmsParams>) -> String {
        let raw = match self
            .shell("content query --uri content://sms/inbox --projection address:body:date")
        {
            Ok(out) => out,
            Err(e) => return error_result(&e),
        };
        let parsed = parsers::parse_content_query(&raw, &["address", "body", "date"], 5000);
        let needle = params.filter.as_ref().map(|f| f.to_lowercase());
        let mut rows: Vec<(String, String, u64)> = parsed
            .into_iter()
            .map(|row| {
                let address = row
                    .get("address")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let body = row
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let date = row
                    .get("date")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                (address, body, date)
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.2));
        if let Some(needle) = needle {
            rows.retain(|(address, body, _)| {
                address.to_lowercase().contains(&needle) || body.to_lowercase().contains(&needle)
            });
        }
        let messages: Vec<Value> = rows
            .into_iter()
            .take(params.limit.max(1))
            .map(|(address, body, date)| {
                let codes = parsers::extract_otp_codes(&body);
                let amounts = parsers::extract_amounts(&body);
                let code = codes.first().cloned();
                json!({
                    "from": address,
                    "body": body,
                    "date": date,
                    "code": code,
                    "codes": codes,
                    "amounts": amounts
                })
            })
            .collect();
        ok_result(json!({"limit": params.limit, "count": messages.len(), "messages": messages}))
    }

    #[tool(description = "Read recent call log entries")]
    async fn phone_get_call_log(&self, Parameters(params): Parameters<CallLogParams>) -> String {
        let raw = match self.shell(
            "content query --uri content://call_log/calls --projection number:duration:type:date",
        ) {
            Ok(out) => out,
            Err(e) => return error_result(&e),
        };
        let parsed =
            parsers::parse_content_query(&raw, &["number", "duration", "type", "date"], 5000);
        let mut rows: Vec<(String, String, String, u64)> = parsed
            .into_iter()
            .map(|row| {
                let number = row
                    .get("number")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let duration = row
                    .get("duration")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let kind = row
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let date = row
                    .get("date")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                (number, duration, kind, date)
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.3));
        let calls: Vec<Value> = rows
            .into_iter()
            .take(params.limit.max(1))
            .map(|(number, duration, kind, date)| {
                let type_name = match kind.as_str() {
                    "1" => "incoming",
                    "2" => "outgoing",
                    "3" => "missed",
                    "4" => "voicemail",
                    "5" => "rejected",
                    "6" => "blocked",
                    _ => "other",
                };
                json!({
                    "number": number,
                    "duration": duration,
                    "type": kind,
                    "type_name": type_name,
                    "date": date
                })
            })
            .collect();
        ok_result(json!({"limit": params.limit, "count": calls.len(), "calls": calls}))
    }

    #[tool(description = "Pull a file from the device to a local path")]
    async fn phone_pull_file(&self, Parameters(params): Parameters<PullParams>) -> String {
        match self.adb_file(&["pull", &params.remote, &params.local]) {
            Ok(out) => {
                ok_result(json!({"remote": params.remote, "local": params.local, "output": out}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Push a local file to the device")]
    async fn phone_push_file(&self, Parameters(params): Parameters<PushParams>) -> String {
        match self.adb_file(&["push", &params.local, &params.remote]) {
            Ok(out) => {
                ok_result(json!({"local": params.local, "remote": params.remote, "output": out}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Grant a runtime permission to an app package")]
    async fn phone_grant_permission(
        &self,
        Parameters(params): Parameters<PermissionParams>,
    ) -> String {
        let command = format!(
            "pm grant {} {}",
            shell_quote(&params.package),
            shell_quote(&params.permission)
        );
        match self.shell(&command) {
            Ok(_) => ok_result(
                json!({"package": params.package, "permission": params.permission, "granted": true}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Record microphone audio with the device sound recorder using media keys")]
    async fn phone_record_sound(
        &self,
        Parameters(params): Parameters<RecordSoundParams>,
    ) -> String {
        let start = Instant::now();
        let launched = self.shell(
            "am start -n com.huawei.soundrecorder/com.android.soundrecorder.RecordListActivity",
        );
        if let Err(e) = launched {
            return error_result(&e);
        }
        std::thread::sleep(Duration::from_millis(800));
        let _ = self.shell("input keyevent 208");
        std::thread::sleep(Duration::from_secs(params.seconds.max(1)));
        let _ = self.shell("input keyevent 208");
        self.record_action("record_sound", start.elapsed().as_millis() as u64);
        ok_result(json!({
            "action": "record_sound",
            "seconds": params.seconds,
            "note": "uses Huawei sound recorder and media key 208; verify the saved file on device"
        }))
    }

    #[tool(
        description = "Capture a phone screenshot to a local file path with optional pure-Rust SoM overlay, crop, and resize"
    )]
    async fn phone_save_screenshot(
        &self,
        Parameters(params): Parameters<ScreenshotParams>,
    ) -> String {
        let (bytes, width, height, som_boxes, raw_bytes) = match self.capture_processed_screenshot(
            params.include_som,
            params.refresh_dom,
            params.observe_mode.as_deref(),
            params.crop,
            params.max_width,
        ) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        if let Some(parent) = std::path::Path::new(&params.output_path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&params.output_path, &bytes) {
            Ok(_) => ok_result(json!({
                "saved_path": params.output_path,
                "bytes": bytes.len(),
                "raw_bytes": raw_bytes,
                "width": width,
                "height": height,
                "som_annotated": params.include_som,
                "som_boxes": som_boxes
            })),
            Err(e) => error_result(&format!("write failed: {}", e)),
        }
    }

    #[tool(
        description = "OCR a screen with Tesseract and return word-level text boxes (offline fallback when accessibility text is empty)"
    )]
    async fn phone_ocr_screen(&self, Parameters(params): Parameters<OcrParams>) -> String {
        let threshold = params.min_confidence.unwrap_or(20);
        match self.ocr_capture_and_read(params.image_path, threshold) {
            Ok((image_path, boxes)) => ok_result(json!({
                "engine": "tesseract",
                "image_path": image_path,
                "min_confidence": threshold,
                "text_boxes": ocr_boxes_to_json(&boxes),
                "count": boxes.len()
            })),
            Err(e) => e.to_json().to_string(),
        }
    }

    #[tool(description = "Detect and respond to a system permission or alert dialog")]
    async fn phone_dismiss_dialog(&self, Parameters(params): Parameters<DismissParams>) -> String {
        let keywords: Vec<&str> = match params.action.as_str() {
            "allow" => vec!["allow", "ok", "yes", "continue"],
            "dismiss" => vec!["dismiss", "close"],
            _ => vec!["deny", "cancel", "no", "disallow"],
        };
        let xml = match self.dump_xml() {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let nodes = Self::parse_nodes(&xml);
        let mut target = None;
        for node in &nodes {
            if !node.clickable {
                continue;
            }
            let label = format!("{} {}", node.text, node.desc).to_lowercase();
            if keywords.iter().any(|k| label.contains(k)) {
                let (x, y) = bounds_center(node.bounds);
                target = Some((x, y, label));
                break;
            }
        }
        let start = Instant::now();
        let result = match target.clone() {
            Some((x, y, _)) => self.shell(&format!("input tap {} {}", x, y)),
            None if params.action == "dismiss" => self.shell("input keyevent 4"),
            None => Err("no matching dialog button found".to_string()),
        };
        self.record_action("dismiss_dialog", start.elapsed().as_millis() as u64);
        match result {
            Ok(_) => ok_result(
                json!({"action": format!("dismiss_dialog({})", params.action), "target": target.map(|t| t.2), "foreground_app": self.foreground_package()}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Long-press an element by index, text, resource_id, or coordinates")]
    async fn phone_long_press(&self, Parameters(params): Parameters<LongPressParams>) -> String {
        if let Err(e) = self.gate_input("long_press") {
            return error_result(&e);
        }
        let target = self.resolve_target_ex(
            params.index,
            params.text.clone(),
            params.resource_id.clone(),
            params.x,
            params.y,
            params.observation_generation,
        );
        let (x, y) = match target {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let duration_ms = params.duration_ms.max(100);
        let start = Instant::now();
        let result = self.shell(&format!(
            "input swipe {} {} {} {} {}",
            x, y, x, y, duration_ms
        ));
        let lat = start.elapsed().as_millis() as u64;
        self.record_action_detail(
            "long_press",
            lat,
            json!({
                "x": x,
                "y": y,
                "index": params.index,
                "text": params.text,
                "resource_id": params.resource_id,
                "duration_ms": duration_ms
            }),
        );
        match result {
            Ok(_) => ok_result(
                json!({"action": "long_press", "x": x, "y": y, "duration_ms": duration_ms, "latency_ms": lat}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Double-tap an element by index, text, resource_id, or coordinates")]
    async fn phone_double_tap(&self, Parameters(params): Parameters<DoubleTapParams>) -> String {
        if let Err(e) = self.gate_input("double_tap") {
            return error_result(&e);
        }
        let target = self.resolve_target_ex(
            params.index,
            params.text.clone(),
            params.resource_id.clone(),
            params.x,
            params.y,
            params.observation_generation,
        );
        let (x, y) = match target {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let start = Instant::now();
        let first = self.shell(&format!("input tap {} {}", x, y));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let second = self.shell(&format!("input tap {} {}", x, y));
        let lat = start.elapsed().as_millis() as u64;
        self.record_action_detail(
            "double_tap",
            lat,
            json!({
                "x": x,
                "y": y,
                "index": params.index,
                "text": params.text,
                "resource_id": params.resource_id
            }),
        );
        match (first, second) {
            (Ok(_), Ok(_)) => {
                ok_result(json!({"action": "double_tap", "x": x, "y": y, "latency_ms": lat}))
            }
            (Err(e), _) | (_, Err(e)) => error_result(&e),
        }
    }

    #[tool(
        description = "Report step budget usage, latency percentiles, transport stats, and efficiency for this session"
    )]
    async fn phone_efficiency_report(
        &self,
        Parameters(params): Parameters<EfficiencyParams>,
    ) -> String {
        let used = self.inner.action_count.load(Ordering::SeqCst) as i32;
        let mut times = self
            .inner
            .latencies
            .lock()
            .map(|t| t.clone())
            .unwrap_or_default();
        let avg = if times.is_empty() {
            0.0
        } else {
            times.iter().sum::<u64>() as f64 / times.len() as f64
        };
        times.sort_unstable();
        let percentile = |p: f64| -> u64 {
            if times.is_empty() {
                0
            } else {
                let idx = (((times.len() - 1) as f64) * p).round() as usize;
                times[idx.min(times.len() - 1)]
            }
        };
        let p50 = percentile(0.50);
        let p95 = percentile(0.95);
        let score = if used <= 0 {
            1.0
        } else {
            params.optimal_steps.max(1) as f64 / used as f64
        };
        ok_result(json!({
            "steps_used": used,
            "steps_remaining": (20 - used).max(0),
            "average_latency_ms": avg,
            "p50_latency_ms": p50,
            "p95_latency_ms": p95,
            "efficiency_score": score,
            "transport_stats": self.inner.adb_client.stats.snapshot()
        }))
    }

    #[tool(
        description = "Wait until the screen content stops changing using fast View Hierarchy fingerprint, uiautomator, or pure-Rust visual diff"
    )]
    async fn phone_wait_for_settle(&self, Parameters(params): Parameters<SettleParams>) -> String {
        let started = Instant::now();
        let deadline = started
            + Duration::from_millis((params.max_wait_seconds.clamp(0.1, 60.0) * 1000.0) as u64);
        let poll = Duration::from_millis(params.poll_interval_ms.unwrap_or(150).clamp(50, 2000));
        let method = params
            .method
            .as_deref()
            .unwrap_or("fast")
            .trim()
            .to_ascii_lowercase();
        let threshold = params.settle_threshold.max(0.0);
        let mut polls = 0u32;

        if method == "visual" {
            let mut prev_img = match self
                .adb_bytes(&["exec-out", "screencap", "-p"])
                .and_then(|b| image::decode_png_rgba(&b))
            {
                Ok(img) => img,
                Err(e) => return error_result(&format!("visual settle screencap failed: {}", e)),
            };
            let mut settled = false;
            let mut last_diff;
            loop {
                tokio::time::sleep(poll).await;
                polls += 1;
                let cur_img = match self
                    .adb_bytes(&["exec-out", "screencap", "-p"])
                    .and_then(|b| image::decode_png_rgba(&b))
                {
                    Ok(img) => img,
                    Err(e) => {
                        return error_result(&format!("visual settle screencap failed: {}", e));
                    }
                };
                let (mean_diff, _changed_ratio) = image::frame_diff_score(&prev_img, &cur_img);
                last_diff = mean_diff;
                prev_img = cur_img;
                if mean_diff <= threshold {
                    settled = true;
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            return ok_result(json!({
                "is_settled": settled,
                "method": "visual_pixel_diff",
                "mean_diff": last_diff,
                "threshold": threshold,
                "polls": polls,
                "elapsed_ms": started.elapsed().as_millis() as u64
            }));
        }

        let probe_fp = || -> (u64, &'static str) {
            if method == "uiautomator" {
                let xml = self.dump_xml().unwrap_or_default();
                (
                    dom_fingerprint(&Self::parse_nodes(&xml)),
                    "uiautomator_fingerprint",
                )
            } else {
                match self.observe_fast_nodes() {
                    Ok((_, nodes)) if !nodes.is_empty() => {
                        (dom_fingerprint(&nodes), "view_hierarchy_fingerprint")
                    }
                    _ => {
                        let xml = self.dump_xml().unwrap_or_default();
                        (
                            dom_fingerprint(&Self::parse_nodes(&xml)),
                            "uiautomator_fingerprint",
                        )
                    }
                }
            }
        };

        let (mut prev_fp, _) = probe_fp();
        let mut actual_method;
        let mut settled = false;
        loop {
            tokio::time::sleep(poll).await;
            polls += 1;
            let (cur_fp, m) = probe_fp();
            actual_method = m;
            if cur_fp == prev_fp {
                settled = true;
                break;
            }
            prev_fp = cur_fp;
            if Instant::now() >= deadline {
                break;
            }
        }
        ok_result(json!({
            "is_settled": settled,
            "method": actual_method,
            "fingerprint": format!("{:016x}", prev_fp),
            "polls": polls,
            "elapsed_ms": started.elapsed().as_millis() as u64
        }))
    }

    #[tool(description = "Wait for the observed DOM to stay unchanged for bounded polls")]
    async fn phone_wait_stable(&self, Parameters(params): Parameters<StableParams>) -> String {
        let required = params.stable_polls.clamp(1, MAX_STABLE_POLLS) as u32;
        let timeout = bounded_timeout(params.timeout_ms);
        let poll = bounded_poll(params.poll_interval_ms);
        let started = Instant::now();
        let mut previous = match self.observe_fields_mode(params.fast_mode).await {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let mut consecutive = 0u32;
        let mut polls = 0u32;
        loop {
            if polls >= MAX_STABILITY_POLLS {
                return ok_result(json!({
                    "stable": false,
                    "reason": "poll_limit",
                    "fast_mode": params.fast_mode,
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            tokio::time::sleep(poll).await;
            let current = match self.observe_fields_mode(params.fast_mode).await {
                Ok(value) => value,
                Err(e) => return error_result(&e),
            };
            polls += 1;
            let (next, stable) =
                stability_update(&previous.dom, &current.dom, consecutive, required);
            consecutive = next;
            if stable {
                return ok_result(json!({
                    "stable": true,
                    "method": if params.fast_mode { "fast_compact_dom" } else { "compact_dom" },
                    "fast_mode": params.fast_mode,
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            if started.elapsed() >= timeout {
                return ok_result(json!({
                    "stable": false,
                    "reason": "timeout",
                    "fast_mode": params.fast_mode,
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            previous = current;
        }
    }

    #[tool(description = "Start recording interaction steps to a JSONL trace file")]
    async fn phone_start_recording(&self, Parameters(params): Parameters<RecordParams>) -> String {
        if let Ok(mut path) = self.inner.recording_path.lock() {
            *path = Some(params.output_path.clone());
        }
        if let Ok(mut steps) = self.inner.trace_steps.lock() {
            steps.clear();
        }
        ok_result(json!({"status": "recording_started", "output_path": params.output_path}))
    }

    #[tool(description = "Stop recording and write the trace file")]
    async fn phone_stop_recording(&self) -> String {
        let path = self
            .inner
            .recording_path
            .lock()
            .ok()
            .and_then(|p| p.clone());
        let steps = self
            .inner
            .trace_steps
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let mut text = String::new();
        for step in &steps {
            text.push_str(&step.to_string());
            text.push('\n');
        }
        let result = match (&path, std::fs::write(path.as_deref().unwrap_or(""), text)) {
            (Some(p), Ok(_)) => ok_result(
                json!({"status": "recording_stopped", "output_path": p, "steps": steps.len()}),
            ),
            _ => error_result("no active recording or write failed"),
        };
        if let Ok(mut p) = self.inner.recording_path.lock() {
            *p = None;
        }
        if let Ok(mut s) = self.inner.trace_steps.lock() {
            s.clear();
        }
        result
    }

    #[tool(
        description = "Replay a recorded interaction trace (tap, long_press, double_tap, type, swipe, press_key, open_app)"
    )]
    async fn phone_replay_trace(&self, Parameters(params): Parameters<ReplayParams>) -> String {
        let content = match std::fs::read_to_string(&params.trace_path) {
            Ok(v) => v,
            Err(e) => return error_result(&format!("cannot read trace: {}", e)),
        };
        let mut executed = 0;
        let mut failed = 0;
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let step: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => {
                    failed += 1;
                    continue;
                }
            };
            let action = step
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("tap")
                .to_string();
            let idx = step.get("index").and_then(|v| v.as_i64()).map(|v| v as i32);
            let txt = step
                .get("text")
                .and_then(|v| v.as_str())
                .map(|v| v.to_string());
            let rid = step
                .get("resource_id")
                .and_then(|v| v.as_str())
                .map(|v| v.to_string());
            let px = step.get("x").and_then(|v| v.as_i64()).map(|v| v as i32);
            let py = step.get("y").and_then(|v| v.as_i64()).map(|v| v as i32);
            let ok = match action.as_str() {
                "type" => {
                    if let Some(val) = txt {
                        if let Some(arr) = step.get("tapped").and_then(Value::as_array)
                            && arr.len() == 2
                            && let (Some(tx), Some(ty)) = (arr[0].as_i64(), arr[1].as_i64())
                        {
                            let _ = self.shell(&format!("input tap {} {}", tx, ty));
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        self.shell(&format!("cmd clipboard set {}", shell_quote(&val)))
                            .and_then(|_| self.shell("input keyevent 279"))
                            .is_ok()
                    } else {
                        false
                    }
                }
                "swipe" => {
                    let from = step.get("from").and_then(Value::as_array);
                    let to = step.get("to").and_then(Value::as_array);
                    let dur = step
                        .get("duration_ms")
                        .and_then(Value::as_i64)
                        .unwrap_or(250);
                    match (from, to) {
                        (Some(f), Some(t)) if f.len() == 2 && t.len() == 2 => {
                            let sx = f[0].as_i64().unwrap_or(0);
                            let sy = f[1].as_i64().unwrap_or(0);
                            let ex = t[0].as_i64().unwrap_or(0);
                            let ey = t[1].as_i64().unwrap_or(0);
                            self.shell(&format!("input swipe {} {} {} {} {}", sx, sy, ex, ey, dur))
                                .is_ok()
                        }
                        _ => false,
                    }
                }
                "press_key" => {
                    let code = step
                        .get("keycode")
                        .and_then(Value::as_i64)
                        .map(|c| c as i32)
                        .or_else(|| step.get("key").and_then(Value::as_str).and_then(key_code));
                    match code {
                        Some(c) => self.shell(&format!("input keyevent {}", c)).is_ok(),
                        None => false,
                    }
                }
                "open_app" => match step.get("package").and_then(Value::as_str) {
                    Some(pkg) if !pkg.is_empty() => self
                        .shell(&format!(
                            "monkey -p {} -c android.intent.category.LAUNCHER 1",
                            shell_quote(pkg)
                        ))
                        .is_ok(),
                    _ => false,
                },
                "double_tap" => {
                    let target = self.resolve_target_ex(
                        idx,
                        if params.enable_self_healing {
                            txt
                        } else {
                            None
                        },
                        if params.enable_self_healing {
                            rid
                        } else {
                            None
                        },
                        px,
                        py,
                        None,
                    );
                    match target {
                        Ok((x, y)) => {
                            let a = self.shell(&format!("input tap {} {}", x, y)).is_ok();
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            let b = self.shell(&format!("input tap {} {}", x, y)).is_ok();
                            a && b
                        }
                        Err(_) => false,
                    }
                }
                _ => {
                    let target = self.resolve_target_ex(
                        idx,
                        if params.enable_self_healing {
                            txt
                        } else {
                            None
                        },
                        if params.enable_self_healing {
                            rid
                        } else {
                            None
                        },
                        px,
                        py,
                        None,
                    );
                    match target {
                        Ok((x, y)) => {
                            let dur = step
                                .get("duration_ms")
                                .and_then(Value::as_i64)
                                .unwrap_or(800);
                            let cmd = if action == "long_press" {
                                format!("input swipe {} {} {} {} {}", x, y, x, y, dur)
                            } else {
                                format!("input tap {} {}", x, y)
                            };
                            self.shell(&cmd).is_ok()
                        }
                        Err(_) => false,
                    }
                }
            };
            if ok {
                executed += 1;
                self.record_action("replay_step", 0);
            } else {
                failed += 1;
            }
        }
        ok_result(
            json!({"executed": executed, "failed": failed, "self_healing": params.enable_self_healing}),
        )
    }

    #[tool(
        description = "Explore an app screen graph with structural fingerprinting and write a QA audit report"
    )]
    async fn phone_crawl_app(&self, Parameters(params): Parameters<CrawlParams>) -> String {
        let package = params
            .target_package
            .unwrap_or_else(|| self.foreground_package());
        let _ = self.shell(&format!(
            "monkey -p {} -c android.intent.category.LAUNCHER 1",
            shell_quote(&package)
        ));
        tokio::time::sleep(Duration::from_millis(600)).await;
        let destructive = [
            "factory reset",
            "erase all",
            "wipe data",
            "delete account",
            "uninstall",
            "log out",
            "sign out",
        ];
        let mut visited: HashSet<String> = HashSet::new();
        let mut tried_per_screen: HashMap<String, HashSet<String>> = HashMap::new();
        let mut screens = 0;
        let mut steps = 0;
        let max_depth = params.max_depth.max(1);
        let step_budget = params.step_budget.max(1);
        while steps < step_budget && screens < max_depth {
            let nodes = match self.observe_fast_nodes() {
                Ok((_, els)) if !els.is_empty() => els,
                _ => {
                    let xml = self.dump_xml().unwrap_or_default();
                    Self::parse_nodes(&xml)
                }
            };
            let fp = format!("{:016x}", dom_fingerprint(&nodes));
            if visited.insert(fp.clone()) {
                screens += 1;
            }
            let tried = tried_per_screen.entry(fp.clone()).or_default();
            let mut next = None;
            for node in &nodes {
                if !node.clickable {
                    continue;
                }
                let label = format!("{} {}", node.text, node.desc).trim().to_string();
                let lower = label.to_lowercase();
                if destructive.iter().any(|word| lower.contains(word)) {
                    continue;
                }
                let (x, y) = bounds_center(node.bounds);
                let sig = format!("{}@{}@{},{}", node.short_id(), label, x, y);
                if tried.contains(&sig) {
                    continue;
                }
                tried.insert(sig);
                next = Some((x, y, label));
                break;
            }
            let start = Instant::now();
            if let Some((x, y, _)) = next {
                let _ = self.shell(&format!("input tap {} {}", x, y));
                self.record_action("crawl_step", start.elapsed().as_millis() as u64);
                steps += 1;
            } else {
                // Exhausted clickable targets on this screen; press BACK to explore sibling screens.
                let _ = self.shell("input keyevent 4");
                self.record_action("crawl_back", start.elapsed().as_millis() as u64);
                steps += 1;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let fg = self.foreground_package();
                if !package.is_empty() && !fg.is_empty() && !fg.eq_ignore_ascii_case(&package) {
                    break;
                }
                continue;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let _ = std::fs::create_dir_all(&params.output_directory);
        let mut report = format!(
            "# QA audit\n\npackage: {}\nscreens: {}\nsteps: {}\n\n",
            package, screens, steps
        );
        for screen in &visited {
            report.push_str(&format!("- screen {}\n", screen));
        }
        let report_path = format!("{}/QA_AUDIT_REPORT.md", params.output_directory);
        let _ = std::fs::write(&report_path, report);
        ok_result(
            json!({"package": package, "screens": screens, "steps": steps, "report": report_path}),
        )
    }

    #[tool(
        description = "List ADB devices and their states. The selected serial can be absent or offline. Use phone_health_check to confirm connectivity."
    )]
    async fn phone_list_devices(&self) -> String {
        let selected = self.current_serial();
        let (list, via_tcp) = match self.inner.adb_client.list_devices_fresh() {
            Ok(list) => (list, true),
            Err(tcp_error) => {
                let failed = |cause: String| {
                    error_result(&format!(
                        "Cannot list ADB devices ({tcp_error}). adb devices -l failed ({cause}). Check the platform-tools installation and ADB server."
                    ))
                };
                let output = match new_command(&adb_bin()).args(["devices", "-l"]).output() {
                    Ok(out) if out.status.success() => out,
                    Ok(out) => return failed(out.status.to_string()),
                    Err(e) => return failed(e.to_string()),
                };
                (
                    adb::parse_devices_l(&String::from_utf8_lossy(&output.stdout)),
                    false,
                )
            }
        };
        let devices: Vec<Value> = list
            .iter()
            .map(|d| {
                let model = d
                    .details
                    .split_whitespace()
                    .find(|p| p.starts_with("model:"))
                    .map(|p| &p[6..])
                    .unwrap_or("");
                json!({
                    "serial": d.serial,
                    "state": d.state,
                    "model": model,
                    "transport": if d.is_usb { "usb" } else { "wifi" },
                    "selected": selected == d.serial
                })
            })
            .collect();
        ok_result(json!({
            "selected": selected,
            "devices": devices,
            "count": devices.len(),
            "via_tcp": via_tcp
        }))
    }

    #[tool(description = "List installed third-party app packages (cached)")]
    async fn phone_list_apps(&self) -> String {
        match self.installed_packages(false) {
            Ok(apps) => ok_result(json!({"packages": apps, "count": apps.len()})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Get the currently foreground app package")]
    async fn phone_get_foreground_app(&self) -> String {
        ok_result(json!({"package": self.foreground_package()}))
    }

    #[tool(description = "Force-stop an app by package name")]
    async fn phone_terminate_app(&self, Parameters(params): Parameters<PackageParams>) -> String {
        match self.shell(&format!("am force-stop {}", shell_quote(&params.package))) {
            Ok(_) => ok_result(json!({"terminated": params.package})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Install an APK from a local filesystem path")]
    async fn phone_install_app(&self, Parameters(params): Parameters<InstallParams>) -> String {
        let mut cmd = new_command(&adb_bin());
        let serial = self
            .resolve_serial()
            .unwrap_or_else(|_| self.current_serial());
        if !serial.is_empty() {
            cmd.arg("-s").arg(&serial);
        }
        let out = cmd.arg("install").arg("-r").arg(&params.path).output();
        match out {
            Ok(o) if o.status.success() => {
                if !serial.is_empty() {
                    self.inner.adb_client.invalidate_packages(&serial);
                }
                ok_result(json!({"installed": params.path}))
            }
            Ok(o) => {
                let msg = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                error_result(msg.trim())
            }
            Err(e) => error_result(&e.to_string()),
        }
    }

    #[tool(description = "Uninstall an app by package name")]
    async fn phone_uninstall_app(&self, Parameters(params): Parameters<PackageParams>) -> String {
        match self.shell(&format!("pm uninstall {}", shell_quote(&params.package))) {
            Ok(text) => {
                if let Ok(serial) = self.resolve_serial() {
                    self.inner.adb_client.invalidate_packages(&serial);
                }
                ok_result(json!({"uninstalled": params.package, "result": text}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Clear all data for an app package")]
    async fn phone_clear_app_data(&self, Parameters(params): Parameters<PackageParams>) -> String {
        match self.shell(&format!("pm clear {}", shell_quote(&params.package))) {
            Ok(text) => ok_result(json!({"cleared": params.package, "result": text})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Read Android logcat with optional buffer, level, package PID, and Rust-side text filter"
    )]
    async fn phone_get_device_logs(&self, Parameters(params): Parameters<LogsParams>) -> String {
        if params.clear {
            let mut clear_cmd = String::from("logcat -c");
            if let Some(buf) = &params.buffer
                && !buf.trim().is_empty()
            {
                clear_cmd.push_str(&format!(" -b {}", shell_quote(buf.trim())));
            }
            if let Err(e) = self.shell(&clear_cmd) {
                return error_result(&e);
            }
        }
        let max_lines = params.lines.clamp(1, 5000);
        let fetch_lines = if params.filter.as_ref().is_some_and(|f| !f.is_empty()) {
            (max_lines * 5).min(10_000)
        } else {
            max_lines
        };
        let mut command = format!("logcat -d -t {}", fetch_lines);
        if let Some(buf) = &params.buffer
            && !buf.trim().is_empty()
        {
            command.push_str(&format!(" -b {}", shell_quote(buf.trim())));
        }
        if let Some(pkg) = &params.package
            && !pkg.trim().is_empty()
            && let Ok(pid_out) = self.shell(&format!("pidof {}", shell_quote(pkg.trim())))
            && let Some(first_pid) = pid_out.split_whitespace().next()
        {
            command.push_str(&format!(" --pid={}", first_pid));
        }
        if let Some(lvl) = &params.level {
            let l = lvl.trim().to_ascii_uppercase();
            if matches!(l.as_str(), "V" | "D" | "I" | "W" | "E" | "F") {
                command.push_str(&format!(" *:{}", l));
            }
        }
        let out = match self.shell_raw(&command) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let raw_text = out.combined_trimmed();
        let filtered_lines: Vec<&str> = if let Some(filter) = &params.filter
            && !filter.is_empty()
        {
            let needle = filter.to_lowercase();
            raw_text
                .lines()
                .filter(|line| line.to_lowercase().contains(&needle))
                .rev()
                .take(max_lines as usize)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        } else {
            raw_text.lines().take(max_lines as usize).collect()
        };
        let joined = filtered_lines.join("\n");
        ok_result(json!({
            "lines": filtered_lines.len(),
            "cleared": params.clear,
            "log": joined
        }))
    }

    #[tool(description = "Drag from one point to another")]
    async fn phone_drag(&self, Parameters(params): Parameters<DragParams>) -> String {
        if let Err(e) = self.gate_input("drag") {
            return error_result(&e);
        }
        let start = Instant::now();
        let result = self.shell(&format!(
            "input swipe {} {} {} {} {}",
            params.start_x,
            params.start_y,
            params.end_x,
            params.end_y,
            params.duration_ms.max(50)
        ));
        self.record_action("drag", start.elapsed().as_millis() as u64);
        match result {
            Ok(_) => ok_result(
                json!({"action": "drag", "from": [params.start_x, params.start_y], "to": [params.end_x, params.end_y]}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Run multiple phone actions in one call (tap, double_tap, long_press, press_key, key_combo, swipe, drag, type, open_app, open_url, open_settings, back, home, wake, shell, set_clipboard, wait_for, wait_settle, delay, observe)"
    )]
    async fn phone_batch(&self, Parameters(params): Parameters<BatchParams>) -> String {
        let started = Instant::now();
        let mut results = Vec::new();
        let mut stopped_early = false;
        for step in &params.steps {
            let name = step
                .get("tool")
                .or_else(|| step.get("action"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = step.get("args").unwrap_or(step);
            let get = |key: &str| args.get(key);
            let num = |key: &str| get(key).and_then(|v| v.as_i64()).map(|v| v as i32);
            let text = |key: &str| get(key).and_then(|v| v.as_str()).map(|v| v.to_string());
            let flag = |key: &str| get(key).and_then(|v| v.as_bool()).unwrap_or(false);
            let outcome: Result<Value, String> = match name.as_str() {
                "tap" | "long_press" | "double_tap" => {
                    let target = self.resolve_target_ex(
                        num("index"),
                        text("text"),
                        text("resource_id"),
                        num("x"),
                        num("y"),
                        num("observation_generation"),
                    );
                    match target {
                        Ok((x, y)) => match name.as_str() {
                            "long_press" => {
                                let dur = num("duration_ms").unwrap_or(800).max(100);
                                self.shell(&format!("input swipe {} {} {} {} {}", x, y, x, y, dur))
                                    .map(|_| json!({"ok": true, "x": x, "y": y}))
                            }
                            "double_tap" => {
                                let first = self.shell(&format!("input tap {} {}", x, y));
                                tokio::time::sleep(Duration::from_millis(80)).await;
                                first
                                    .and_then(|_| self.shell(&format!("input tap {} {}", x, y)))
                                    .map(|_| json!({"ok": true, "x": x, "y": y}))
                            }
                            _ => self
                                .shell(&format!("input tap {} {}", x, y))
                                .map(|_| json!({"ok": true, "x": x, "y": y})),
                        },
                        Err(e) => Err(e),
                    }
                }
                "press_key" | "key" => {
                    let key = text("key").unwrap_or_default();
                    match key_code(&key) {
                        Some(code) => self
                            .shell(&format!("input keyevent {}", code))
                            .map(|_| json!({"ok": true, "key": key, "keycode": code})),
                        None => Err(format!("unsupported key: {}", key)),
                    }
                }
                "key_combo" => {
                    let keys: Vec<String> = get("keys")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut codes = Vec::new();
                    let mut bad = None;
                    for k in &keys {
                        match key_code(k) {
                            Some(c) => codes.push(c.to_string()),
                            None => {
                                bad = Some(k.clone());
                                break;
                            }
                        }
                    }
                    if let Some(k) = bad {
                        Err(format!("unsupported key in key_combo: {}", k))
                    } else if codes.is_empty() {
                        Err("key_combo requires non-empty keys array".to_string())
                    } else {
                        self.shell(&format!("input keycombination {}", codes.join(" ")))
                            .map(|_| json!({"ok": true, "keys": keys}))
                    }
                }
                "back" => self
                    .shell("input keyevent 4")
                    .map(|_| json!({"ok": true, "key": "BACK"})),
                "home" => self
                    .shell("input keyevent 3")
                    .map(|_| json!({"ok": true, "key": "HOME"})),
                "wake" => {
                    let r = self.shell("input keyevent 224");
                    if let Ok(serial) = self.resolve_serial() {
                        self.inner.adb_client.invalidate_screen_state(&serial);
                    }
                    r.map(|_| json!({"ok": true}))
                }
                "swipe" | "drag" => {
                    let dur = num("duration_ms")
                        .unwrap_or(if name == "drag" { 500 } else { 250 })
                        .max(50);
                    let cmd = match (num("start_x"), num("start_y"), num("end_x"), num("end_y")) {
                        (Some(a), Some(b), Some(c), Some(d)) => {
                            format!("input swipe {} {} {} {} {}", a, b, c, d, dur)
                        }
                        _ => {
                            let (w, h) = self.screen_size();
                            let dist = match text("distance").as_deref() {
                                Some("short") => 300,
                                Some("long") => 1000,
                                _ => 600,
                            };
                            match text("direction").unwrap_or_default().as_str() {
                                "down" => format!(
                                    "input swipe {} {} {} {} {}",
                                    w / 2,
                                    h / 3,
                                    w / 2,
                                    h / 3 + dist,
                                    dur
                                ),
                                "left" => format!(
                                    "input swipe {} {} {} {} {}",
                                    w * 3 / 4,
                                    h / 2,
                                    w * 3 / 4 - dist,
                                    h / 2,
                                    dur
                                ),
                                "right" => format!(
                                    "input swipe {} {} {} {} {}",
                                    w / 4,
                                    h / 2,
                                    w / 4 + dist,
                                    h / 2,
                                    dur
                                ),
                                _ => format!(
                                    "input swipe {} {} {} {} {}",
                                    w / 2,
                                    h * 2 / 3,
                                    w / 2,
                                    h * 2 / 3 - dist,
                                    dur
                                ),
                            }
                        }
                    };
                    self.shell(&cmd).map(|_| json!({"ok": true}))
                }
                "type" => {
                    let value = text("text")
                        .or_else(|| text("input_text"))
                        .unwrap_or_default();
                    let target_res = if num("index").is_some()
                        || text("text_target").is_some()
                        || text("resource_id").is_some()
                    {
                        match self.resolve_target_ex(
                            num("index"),
                            text("text_target"),
                            text("resource_id"),
                            None,
                            None,
                            num("observation_generation"),
                        ) {
                            Ok((px, py)) => {
                                let r = self.shell(&format!("input tap {} {}", px, py));
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                r
                            }
                            Err(e) => Err(e),
                        }
                    } else {
                        Ok(String::new())
                    };
                    target_res.and_then(|_| {
                        if flag("clear_existing") {
                            let _ = self.shell(
                                "input keycombination 113 29 2>/dev/null; input keyevent 67",
                            );
                        }
                        self.shell(&format!("cmd clipboard set {}", shell_quote(&value)))
                            .and_then(|_| self.shell("input keyevent 279"))
                            .and_then(|_| {
                                if flag("press_enter") {
                                    self.shell("input keyevent 66")
                                } else {
                                    Ok(String::new())
                                }
                            })
                            .map(|_| json!({"ok": true, "chars": value.chars().count()}))
                    })
                }
                "open_app" => {
                    let app = text("app_name")
                        .or_else(|| text("package"))
                        .unwrap_or_default();
                    let all_pkgs = self.installed_packages(true).unwrap_or_default();
                    let (resolved, _) = parsers::resolve_app_package(&app, &all_pkgs);
                    match resolved {
                        Some(pkg) => self
                            .shell(&format!(
                                "monkey -p {} -c android.intent.category.LAUNCHER 1",
                                shell_quote(&pkg)
                            ))
                            .map(|_| json!({"ok": true, "package": pkg})),
                        None => Err(format!("could not resolve app '{}'", app)),
                    }
                }
                "open_url" => {
                    let url = text("url").unwrap_or_default();
                    if !url.starts_with("http://") && !url.starts_with("https://") {
                        Err("url must start with http:// or https://".to_string())
                    } else {
                        self.shell(&format!(
                            "am start -a android.intent.action.VIEW -d {}",
                            shell_quote(&url)
                        ))
                        .map(|_| json!({"ok": true, "url": url}))
                    }
                }
                "open_settings" => {
                    let sec = text("section").unwrap_or_default().to_lowercase();
                    let act = match sec.as_str() {
                        "wifi" | "wi-fi" => "android.settings.WIFI_SETTINGS",
                        "bluetooth" => "android.settings.BLUETOOTH_SETTINGS",
                        "apps" => "android.settings.APPLICATION_SETTINGS",
                        "display" => "android.settings.DISPLAY_SETTINGS",
                        "battery" => "android.settings.BATTERY_SAVER_SETTINGS",
                        _ => "android.settings.SETTINGS",
                    };
                    self.shell(&format!("am start -a {}", act))
                        .map(|_| json!({"ok": true, "section": sec}))
                }
                "shell" => {
                    let cmd = text("command").unwrap_or_default();
                    self.shell(&cmd)
                        .map(|out| json!({"ok": true, "output": out}))
                }
                "set_clipboard" => {
                    let val = text("text").unwrap_or_default();
                    self.shell(&format!("cmd clipboard set {}", shell_quote(&val)))
                        .map(|_| json!({"ok": true}))
                }
                "wait_for" => {
                    let want = text("text").unwrap_or_default().to_lowercase();
                    let timeout_ms = num("timeout_ms").unwrap_or(5000).clamp(100, 30_000) as u64;
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                    let mut found = false;
                    loop {
                        let nodes = match self.observe_fast_nodes() {
                            Ok((_, els)) if !els.is_empty() => els,
                            _ => Self::parse_nodes(&self.dump_xml().unwrap_or_default()),
                        };
                        if nodes.iter().any(|n| {
                            format!("{} {}", n.text, n.desc)
                                .to_lowercase()
                                .contains(&want)
                        }) {
                            found = true;
                            break;
                        }
                        if Instant::now() >= deadline {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    if found {
                        Ok(json!({"ok": true, "met": true}))
                    } else {
                        Err(format!(
                            "wait_for '{}' timed out after {}ms",
                            want, timeout_ms
                        ))
                    }
                }
                "wait_settle" => {
                    let ms = num("max_wait_ms").unwrap_or(2000).clamp(100, 15_000) as u64;
                    let deadline = Instant::now() + Duration::from_millis(ms);
                    let mut prev = self
                        .observe_fast_nodes()
                        .map(|(_, n)| dom_fingerprint(&n))
                        .unwrap_or(0);
                    let mut settled = false;
                    while Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let cur = self
                            .observe_fast_nodes()
                            .map(|(_, n)| dom_fingerprint(&n))
                            .unwrap_or(0);
                        if cur == prev && cur != 0 {
                            settled = true;
                            break;
                        }
                        prev = cur;
                    }
                    Ok(json!({"ok": true, "is_settled": settled}))
                }
                "observe" => {
                    let mode = text("mode").unwrap_or_else(|| "auto".to_string());
                    self.observe_core(
                        &mode,
                        true,
                        false,
                        flag("diff_only"),
                        false,
                        false,
                        None,
                        false,
                    )
                }
                "delay" => {
                    tokio::time::sleep(Duration::from_millis(
                        num("ms").unwrap_or(100).clamp(0, 30_000) as u64,
                    ))
                    .await;
                    Ok(json!({"ok": true}))
                }
                _ => Err(format!("unsupported batch tool: {}", name)),
            };
            self.record_action("batch_step", 0);
            let is_err = outcome.is_err();
            let (ok_value, error_text) = match outcome {
                Ok(value) => (Some(value), None),
                Err(message) => (None, Some(message)),
            };
            results.push(json!({"tool": name, "result": ok_value, "error": error_text}));
            if is_err && params.stop_on_error {
                stopped_early = true;
                break;
            }
        }
        let mut resp = json!({
            "steps": results.len(),
            "stopped_early": stopped_early,
            "latency_ms": started.elapsed().as_millis() as u64,
            "results": results,
            "compact_dom": ""
        });
        if params.list_elements {
            let mode = params.observe_mode.as_deref().unwrap_or("auto");
            match self.observe_core(
                mode,
                true,
                false,
                params.diff_only,
                false,
                false,
                None,
                false,
            ) {
                Ok(obs) => {
                    resp["compact_dom"] = obs["compact_dom"].clone();
                    resp["observation_generation"] = obs["observation_generation"].clone();
                    resp["foreground_app"] = obs["foreground_app"].clone();
                    if let Some(diff) = obs.get("diff") {
                        resp["diff"] = diff.clone();
                    }
                }
                Err(e) => {
                    resp["observe_error"] = json!(e);
                }
            }
        }
        ok_result(resp)
    }

    #[tool(description = "Return the current screen as a PNG image content block")]
    async fn phone_take_screenshot(&self) -> Result<CallToolResult, McpError> {
        let bytes = self
            .adb_bytes(&["exec-out", "screencap", "-p"])
            .unwrap_or_default();
        if bytes.len() < 100 {
            return Err(McpError::internal_error(
                "screencap returned no image data (secure window or unsupported device)"
                    .to_string(),
                None,
            ));
        }
        let encoded = base64::prelude::BASE64_STANDARD.encode(&bytes);
        Ok(CallToolResult::success(vec![ContentBlock::image(
            encoded,
            "image/png",
        )]))
    }

    #[tool(description = "Get the current device orientation")]
    async fn phone_get_orientation(&self) -> String {
        let combined = self
            .shell("settings get system user_rotation; printf '__PH_ORI__\\n'; dumpsys window | grep mCurrentRotation")
            .unwrap_or_default();
        let (rotation, window) = combined
            .split_once("__PH_ORI__")
            .unwrap_or((combined.as_str(), ""));
        let rot = rotation.trim();
        let name = match rot {
            "1" | "3" => "landscape",
            _ => "portrait",
        };
        ok_result(json!({
            "orientation": name,
            "user_rotation": rot,
            "window": window.trim()
        }))
    }

    #[tool(description = "Set device orientation (portrait or landscape)")]
    async fn phone_set_orientation(
        &self,
        Parameters(params): Parameters<OrientationParams>,
    ) -> String {
        let value = match params.orientation.to_lowercase().as_str() {
            "portrait" => "0",
            "landscape" => "1",
            "reverse_portrait" => "2",
            "reverse_landscape" => "3",
            other => return error_result(&format!("unsupported orientation: {}", other)),
        };
        let cmd = format!(
            "settings put system accelerometer_rotation 0 && settings put system user_rotation {}",
            value
        );
        match self.shell(&cmd) {
            Ok(_) => {
                if let Ok(serial) = self.resolve_serial() {
                    self.inner.adb_client.invalidate_display(&serial);
                }
                ok_result(json!({"orientation": params.orientation, "user_rotation": value}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Override device GPS location with a mock provider")]
    async fn phone_set_location(&self, Parameters(params): Parameters<LocationParams>) -> String {
        let mut loc_cmd = format!(
            "cmd location providers set-test-provider-location oc-mock --location {},{}",
            params.latitude, params.longitude
        );
        if let Some(accuracy) = params.accuracy {
            loc_cmd.push_str(&format!(" --accuracy {}", accuracy));
        }
        let combined = format!(
            "appops set 2000 android:mock_location allow 2>/dev/null; cmd location providers add-test-provider oc-mock --supportsAltitude 2>/dev/null; cmd location providers set-test-provider-enabled oc-mock true 2>/dev/null; {}",
            loc_cmd
        );
        match self.shell(&combined) {
            Ok(_) => ok_result(
                json!({"provider": "oc-mock", "latitude": params.latitude, "longitude": params.longitude}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Remove the mocked GPS location provider")]
    async fn phone_clear_location(&self) -> String {
        match self.shell("cmd location providers remove-test-provider oc-mock") {
            Ok(_) => ok_result(json!({"provider": "oc-mock", "removed": true})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Start screen video recording using frame capture")]
    async fn phone_start_screen_recording(
        &self,
        Parameters(params): Parameters<ScreenRecordParams>,
    ) -> String {
        if self
            .inner
            .screen_handle
            .lock()
            .map(|h| h.is_some())
            .unwrap_or(false)
        {
            return error_result("screen recording already active");
        }
        let dir = std::env::temp_dir()
            .join(format!(
                "oc_screen_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            ))
            .to_string_lossy()
            .to_string();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return error_result(&format!("cannot create frame dir: {}", e));
        }
        let stop = Arc::new(AtomicBool::new(false));
        if let Ok(mut slot) = self.inner.screen_stop.lock() {
            *slot = Some(stop.clone());
        }
        if let Ok(mut slot) = self.inner.screen_dir.lock() {
            *slot = Some(dir.clone());
        }
        if let Ok(mut slot) = self.inner.screen_output.lock() {
            *slot = Some(params.output_path.clone());
        }
        if let Ok(mut slot) = self.inner.screen_fps.lock() {
            *slot = params.fps;
        }
        self.inner.screen_attempts.store(0, Ordering::SeqCst);
        let harness = self.clone();
        let stop_thread = stop.clone();
        let dir_thread = dir.clone();
        let attempts_thread = self.inner.screen_attempts.clone();
        let fps_thread = params.fps.max(1.0);
        let handle = thread::spawn(move || {
            let interval = Duration::from_millis((1000.0 / fps_thread) as u64);
            let mut frame = 0u64;
            while !stop_thread.load(Ordering::SeqCst) {
                attempts_thread.fetch_add(1, Ordering::SeqCst);
                if let Ok(bytes) = harness.adb_bytes(&["exec-out", "screencap", "-p"])
                    && bytes.len() > 100
                {
                    let path = format!("{}/frame_{:05}.png", dir_thread, frame);
                    let _ = std::fs::write(path, &bytes);
                    frame += 1;
                }
                thread::sleep(interval);
            }
        });
        if let Ok(mut slot) = self.inner.screen_handle.lock() {
            *slot = Some(handle);
        }
        ok_result(
            json!({"status": "screen_recording_started", "frames_dir": dir, "fps": params.fps, "output_path": params.output_path}),
        )
    }

    #[tool(description = "Stop screen recording and encode frames to MP4")]
    async fn phone_stop_screen_recording(&self) -> String {
        if let Ok(slot) = self.inner.screen_stop.lock()
            && let Some(flag) = slot.as_ref()
        {
            flag.store(true, Ordering::SeqCst);
        }
        if let Ok(mut slot) = self.inner.screen_handle.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
        let dir = self
            .inner
            .screen_dir
            .lock()
            .ok()
            .and_then(|d| d.clone())
            .unwrap_or_default();
        let output = self
            .inner
            .screen_output
            .lock()
            .ok()
            .and_then(|o| o.clone())
            .unwrap_or_default();
        let fps = self.inner.screen_fps.lock().map(|f| *f).unwrap_or(4.0);
        let frames = std::fs::read_dir(&dir).map(|r| r.count()).unwrap_or(0);
        let encode = new_command("ffmpeg")
            .args(watch_ffmpeg_args(&dir, fps, &output))
            .output();
        let is_watch_dir = self
            .inner
            .watch_sessions
            .lock()
            .map(|sessions| sessions.values().any(|w| w.frames_dir == dir))
            .unwrap_or(false);
        let result = match encode {
            Ok(o) if o.status.success() => {
                let bytes = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
                if !is_watch_dir && !dir.is_empty() {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                ok_result(
                    json!({"status": "screen_recording_stopped", "output_path": output, "frames": frames, "bytes": bytes}),
                )
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let tail: String = stderr
                    .chars()
                    .rev()
                    .take(400)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                error_result(tail.trim())
            }
            Err(e) => error_result(&format!("ffmpeg failed: {}", e)),
        };
        if let Ok(mut slot) = self.inner.screen_stop.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.inner.screen_dir.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.inner.screen_output.lock() {
            *slot = None;
        }
        result
    }

    #[tool(
        description = "Pair a wireless Android device by mDNS service name or host:port and pairing code"
    )]
    async fn phone_pair(&self, Parameters(params): Parameters<PairParams>) -> String {
        let endpoint = match resolve_pair_endpoint(&params.endpoint) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let code = params.code.trim();
        if code.len() < 6 || code.len() > 10 || !code.chars().all(|c| c.is_ascii_digit()) {
            return error_result("pairing code must be 6 to 10 digits");
        }
        let output = new_command(&adb_bin())
            .arg("pair")
            .arg(&endpoint)
            .arg(code)
            .output();
        let output = match output {
            Ok(value) => value,
            Err(e) => return error_result(&format!("adb pair failed: {}", e)),
        };
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.status.success() || text.to_lowercase().contains("failed") {
            return error_result(text.trim());
        }
        let mut registry = load_registry();
        registry.last_pairing = Some(endpoint.clone());
        registry.upsert(&endpoint, &endpoint, &params.label);
        if let Err(e) = save_registry(&registry) {
            return error_result(&e);
        }
        ok_result(json!({
            "paired": endpoint,
            "next_tool": "phone_connect",
            "registry": registry_path().to_string_lossy()
        }))
    }

    #[tool(
        description = "Connect to a paired device at host:port and record it in the device registry"
    )]
    async fn phone_connect(&self, Parameters(params): Parameters<ConnectParams>) -> String {
        let endpoint = match params.endpoint {
            Some(value) if !value.trim().is_empty() => value.trim().to_string(),
            _ => match load_registry().last_pairing {
                Some(value) => value,
                None => return error_result("endpoint required (or pair a device first)"),
            },
        };
        if !valid_endpoint(&endpoint) {
            return error_result(&format!("invalid endpoint: {}", endpoint));
        }
        let tcp_res = self.inner.adb_client.host_command(
            &format!("host:connect:{}", endpoint),
            Duration::from_secs(10),
        );
        let text = match tcp_res {
            Ok(msg) => msg,
            Err(_) => {
                let output = new_command(&adb_bin())
                    .arg("connect")
                    .arg(&endpoint)
                    .output();
                let output = match output {
                    Ok(value) => value,
                    Err(e) => return error_result(&format!("adb connect failed: {}", e)),
                };
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if !output.status.success() {
                    return error_result(combined.trim());
                }
                combined
            }
        };
        let lowered = text.to_lowercase();
        let connected = lowered.contains("connected to") || lowered.contains("already connected");
        if lowered.contains("failed to connect") || lowered.contains("cannot connect") || !connected
        {
            return error_result(text.trim());
        }
        self.inner.adb_client.invalidate_device(&endpoint);
        let mut registry = load_registry();
        registry.upsert(&endpoint, &endpoint, &params.label);
        registry.primary = endpoint.clone();
        if let Err(e) = save_registry(&registry) {
            return error_result(&e);
        }
        let pin = serial_pin();
        let pinned = pin.is_some_and(|value| value != endpoint);
        if !pinned {
            self.set_serial(&endpoint);
        }
        ok_result(json!({
            "connected": endpoint,
            "active_serial": self.current_serial(),
            "primary": registry.primary,
            "registry": registry_path().to_string_lossy(),
            "env_pin_overrode": pinned
        }))
    }

    #[tool(description = "Set the primary device serial used by all other phone tools")]
    async fn phone_use(&self, Parameters(params): Parameters<SerialParams>) -> String {
        let serial = params.serial.trim();
        if !valid_serial(serial) {
            return error_result(&format!("invalid serial: {}", params.serial));
        }
        if let Some(pin) = serial_pin()
            && pin != serial
        {
            return error_result(&format!(
                "serial pinned by environment ({}={}); unset it to switch",
                if std::env::var("PHONE_HARNESS_SERIAL").is_ok() {
                    "PHONE_HARNESS_SERIAL"
                } else {
                    "ANDROID_SERIAL"
                },
                pin
            ));
        }
        let mut registry = load_registry();
        registry.upsert(serial, "", "");
        registry.primary = serial.to_string();
        if let Err(e) = save_registry(&registry) {
            return error_result(&e);
        }
        self.set_serial(serial);
        ok_result(json!({
            "active_serial": self.current_serial(),
            "primary": registry.primary,
            "registry": registry_path().to_string_lossy()
        }))
    }

    #[tool(description = "Forget a device entry in the registry and stop using it as primary")]
    async fn phone_forget(&self, Parameters(params): Parameters<SerialParams>) -> String {
        let serial = params.serial.trim();
        if serial.is_empty() {
            return error_result("serial is required");
        }
        let mut registry = load_registry();
        let removed = registry.forget(serial);
        if let Err(e) = save_registry(&registry) {
            return error_result(&e);
        }
        if self.current_serial() == serial && serial_pin().is_none() {
            self.set_serial(&registry.primary);
        }
        ok_result(json!({
            "forgot": serial,
            "removed": removed,
            "primary": registry.primary,
            "active_serial": self.current_serial(),
            "remaining": registry.entries.len()
        }))
    }

    #[tool(description = "Read the local phone harness JSON config under the user home directory")]
    async fn phone_config_get(&self) -> String {
        let (config, exists) = read_config();
        ok_result(json!({
            "path": config_path().to_string_lossy(),
            "exists": exists,
            "version": PHONE_HARNESS_VERSION,
            "platform": config.platform,
            "adb": config.adb,
            "serial": config.serial
        }))
    }

    #[tool(description = "Set one config key (platform, adb, or serial) in the local JSON config")]
    async fn phone_config_set(&self, Parameters(params): Parameters<ConfigSetParams>) -> String {
        if !valid_config_key(&params.key) {
            return error_result(&format!(
                "unsupported config key '{}' (allowed: platform, adb, serial)",
                params.key
            ));
        }
        let (mut config, _) = read_config();
        set_config_value(&mut config, &params.key, &params.value);
        let path = config_path();
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return error_result(&format!("cannot create config dir: {}", e));
        }
        let body = match serde_json::to_string_pretty(&config) {
            Ok(body) => body,
            Err(e) => return error_result(&format!("cannot serialize config: {}", e)),
        };
        if let Err(e) = std::fs::write(&path, body) {
            return error_result(&format!("cannot write config: {}", e));
        }
        ok_result(json!({
            "key": params.key,
            "value": params.value,
            "path": path.to_string_lossy(),
            "config": config
        }))
    }

    #[tool(
        description = "Report cloud device lifecycle status (requires PHONE_HARNESS_CLOUD_URL and PHONE_HARNESS_CLOUD_KEY)"
    )]
    async fn phone_cloud_status(&self) -> String {
        handle_cloud_action(CloudAction::Status)
    }

    #[tool(description = "Start a cloud device (requires cloud config and a wired backend)")]
    async fn phone_cloud_start(&self) -> String {
        handle_cloud_action(CloudAction::Start)
    }

    #[tool(description = "Stop a cloud device (requires cloud config and a wired backend)")]
    async fn phone_cloud_stop(&self) -> String {
        handle_cloud_action(CloudAction::Stop)
    }

    #[tool(
        description = "Check for updates offline using the built-in version constant; makes no network calls"
    )]
    async fn phone_update_check(&self) -> String {
        ok_result(json!({
            "current_version": PHONE_HARNESS_VERSION,
            "latest_version": PHONE_HARNESS_VERSION,
            "update_available": false,
            "offline": true,
            "source": "built-in version constant",
            "note": "offline-only check; no network request was made"
        }))
    }

    #[tool(
        description = "Open a video source on the phone and start bounded frame capture for watching"
    )]
    async fn phone_watch_start(&self, Parameters(params): Parameters<WatchStartParams>) -> String {
        let source = match validate_watch_source(params.url.as_deref(), params.path.as_deref()) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let fps = match validate_watch_fps(params.fps) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let max_seconds = match validate_watch_seconds(params.max_seconds) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let session_id = format!(
            "watch-{}-{}",
            self.inner.watch_seq.fetch_add(1, Ordering::SeqCst) + 1,
            now_ms()
        );
        let video_path = watch_video_path(params.output_path.as_deref(), &session_id);
        let source_label = source.label().to_string();
        if let Err(e) = self.shell(&watch_open_command(&source)) {
            return watch_error_detail(
                "source_open_failed",
                Some(&session_id),
                &format!("failed to open source on phone: {}", e),
            );
        }
        let started_text = self
            .phone_start_screen_recording(Parameters(ScreenRecordParams {
                output_path: video_path.clone(),
                fps: fps as f64,
            }))
            .await;
        let started: Value = match serde_json::from_str(&started_text) {
            Ok(value) => value,
            Err(_) => {
                return watch_error("invalid_recorder_start_response", Some(&session_id));
            }
        };
        if started["status"] != "success" {
            let reason = started["message"]
                .as_str()
                .unwrap_or("recorder start failed");
            return watch_error_detail("recorder_start_failed", Some(&session_id), reason);
        }
        let frames_dir = started["result"]["frames_dir"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let deadline_ms = now_ms() + (max_seconds as u64) * 1000;
        let session = WatchSession {
            session_id: session_id.clone(),
            started: Instant::now(),
            deadline_ms,
            max_seconds,
            frames_dir,
            video_path: video_path.clone(),
            fps,
            source,
        };
        if let Ok(mut sessions) = self.inner.watch_sessions.lock() {
            if sessions.len() >= WATCH_MAX_SESSIONS
                && let Some(oldest) = sessions.keys().next().cloned()
            {
                sessions.remove(&oldest);
            }
            sessions.insert(session_id.clone(), session);
        }
        ok_result(json!({
            "status": "watch_capture_started",
            "session_id": session_id,
            "video_path": video_path,
            "source": source_label,
            "frames_dir": started["result"]["frames_dir"],
            "fps": fps,
            "max_seconds": max_seconds,
            "deadline_unix_ms": deadline_ms,
            "audio": false
        }))
    }

    #[tool(description = "Stop a watch capture and encode real frames to a local video-only MP4")]
    async fn phone_watch_stop(&self, Parameters(params): Parameters<WatchStopParams>) -> String {
        let requested_id = params.session_id.trim();
        let session = match self
            .inner
            .watch_sessions
            .lock()
            .ok()
            .and_then(|sessions| sessions.get(requested_id).cloned())
        {
            Some(value) => value,
            None => return error_result(&format!("unknown watch session: {}", requested_id)),
        };
        let session_id = session.session_id.as_str();
        let stopped_text = self.phone_stop_screen_recording().await;
        let frames = count_watch_frames(&session.frames_dir);
        if frames == 0 {
            let security = self
                .build_security_report(
                    &[],
                    Some("screencap produced 0 bytes (a FLAG_SECURE window suppresses the pixel buffer)".to_string()),
                )
                .to_json();
            // A refused capture with direct window evidence is secure_window,
            // never a generic no_frames_captured.
            if security["classification"] == "SECURE_CONFIRMED" {
                return watch_error_security(
                    "secure_window",
                    session_id,
                    "screencap returned no pixels and the target window sets FLAG_SECURE; no analysis was attempted",
                    security,
                );
            }
            let attempts = self.inner.screen_attempts.load(Ordering::SeqCst);
            if attempts > 0 {
                return watch_error_security(
                    "secure_window",
                    session_id,
                    "screencap returned no pixels; no analysis was attempted",
                    security,
                );
            }
            return watch_error_security(
                "no_frames_captured",
                session_id,
                "the recorder produced no frames; no analysis was attempted",
                security,
            );
        }
        let stopped: Value = match serde_json::from_str(&stopped_text) {
            Ok(value) => value,
            Err(_) => {
                return watch_error_detail(
                    "encode_failed",
                    Some(session_id),
                    "invalid recorder stop response",
                );
            }
        };
        if stopped["status"] != "success" {
            let reason = stopped["message"]
                .as_str()
                .unwrap_or("ffmpeg encoding failed");
            return watch_error_detail(
                "encode_failed",
                Some(session_id),
                &format!("{}\n{}", reason, FFMPEG_INSTALL_HINT),
            );
        }
        let elapsed = session.started.elapsed();
        let bytes = std::fs::metadata(&session.video_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        let security_frames: Vec<SecurityFrame> = security_frame_paths(
            None,
            Some(&session.frames_dir),
            bounded_security_frames(SECURITY_DEFAULT_FRAMES),
        )
        .unwrap_or_default()
        .into_iter()
        .map(SecurityFrame::Path)
        .collect();
        let security = self.build_security_report(&security_frames, None).to_json();
        ok_result(json!({
            "session_id": session_id,
            "video_path": session.video_path,
            "frames": frames,
            "bytes": bytes,
            "fps": session.fps,
            "max_seconds": session.max_seconds,
            "duration_real": elapsed.as_secs_f64(),
            "truncated": now_ms() >= session.deadline_ms,
            "source": session.source.label(),
            "audio": false,
            "security": security
        }))
    }

    #[tool(
        description = "Analyze a captured video with the local watch script; never uses a cloud engine"
    )]
    async fn phone_watch_analyze(
        &self,
        Parameters(params): Parameters<WatchAnalyzeParams>,
    ) -> String {
        let question = match validate_watch_question(&params.question) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let detail = match validate_watch_detail(&params.detail) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let timeout = match validate_watch_timeout(params.timeout_seconds) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let video_path = params.video_path.trim();
        if !std::path::Path::new(video_path).is_file() {
            return error_result(&format!("video_path is not a regular file: {}", video_path));
        }
        let out_dir = watch_out_dir();
        if let Err(e) = std::fs::create_dir_all(&out_dir) {
            return error_result(&format!("cannot create watch out-dir: {}", e));
        }
        let mut cmd = new_command(&watch_python());
        cmd.args(watch_args(
            &watch_script(),
            video_path,
            &detail,
            &question,
            &out_dir,
        ));
        let output = match run_bounded_command(cmd, Duration::from_secs(timeout as u64)) {
            Ok(value) => value,
            Err(e) => {
                return error_result(&format!("{}\n{}", e, WATCH_SETUP_HINT));
            }
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: String = stderr
                .chars()
                .rev()
                .take(400)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            return error_result(&format!(
                "watch script failed (exit {}): {}\n{}",
                output.status, tail, WATCH_SETUP_HINT
            ));
        }
        let (report_text, report_path) = match find_watch_report(&out_dir) {
            Some(path) => (
                std::fs::read_to_string(&path).unwrap_or_default(),
                path.to_string_lossy().to_string(),
            ),
            None => (
                String::from_utf8_lossy(&output.stdout).to_string(),
                String::new(),
            ),
        };
        if report_text.trim().is_empty() {
            return error_result("watch script produced no report");
        }
        let report = parse_watch_report(&report_text);
        ok_result(json!({
            "answer": report.answer,
            "frames": serde_json::to_value(&report.frames).unwrap_or_else(|_| json!([])),
            "transcript_present": report.transcript_present,
            "transcript_cues": serde_json::to_value(&report.transcript_cues).unwrap_or_else(|_| json!([])),
            "report_path": report_path,
            "engine": "local",
            "audio": false
        }))
    }

    #[tool(
        description = "Capture a phone video, encode it locally, and answer a question from real frames"
    )]
    async fn phone_watch(&self, Parameters(params): Parameters<WatchParams>) -> String {
        let question = match validate_watch_question(&params.question) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let detail = match validate_watch_detail(&params.detail) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let timeout = match validate_watch_timeout(params.timeout_seconds) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let fps = match validate_watch_fps(params.fps) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        let max_seconds = match validate_watch_seconds(params.max_seconds) {
            Ok(value) => value,
            Err(e) => return error_result(&e),
        };
        if let Err(e) = validate_watch_source(params.url.as_deref(), params.path.as_deref()) {
            return error_result(&e);
        }
        let started_text = self
            .phone_watch_start(Parameters(WatchStartParams {
                url: params.url.clone(),
                path: params.path.clone(),
                fps,
                max_seconds,
                output_path: params.output_path.clone(),
            }))
            .await;
        let started: Value = match serde_json::from_str(&started_text) {
            Ok(value) => value,
            Err(_) => return error_result("invalid watch start response"),
        };
        if started["status"] != "success" {
            return started_text;
        }
        let session_id = started["result"]["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let video_path = started["result"]["video_path"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        tokio::time::sleep(Duration::from_secs(max_seconds as u64)).await;
        let stopped_text = self
            .phone_watch_stop(Parameters(WatchStopParams {
                session_id: session_id.clone(),
            }))
            .await;
        let stopped: Value = match serde_json::from_str(&stopped_text) {
            Ok(value) => value,
            Err(_) => {
                return watch_error_detail(
                    "invalid_watch_stop_response",
                    Some(&session_id),
                    "capture state is preserved for retry",
                );
            }
        };
        if stopped["status"] != "success" {
            let mut error = stopped.clone();
            let retry = "capture state is preserved; retry phone_watch_stop or phone_watch_analyze";
            let detail = stopped["detail"].as_str().unwrap_or("");
            error["detail"] = json!(format!("{} {}", detail, retry).trim());
            error["session_id"] = json!(session_id);
            return error.to_string();
        }
        let analyzed_text = self
            .phone_watch_analyze(Parameters(WatchAnalyzeParams {
                video_path: video_path.clone(),
                question: question.clone(),
                detail,
                timeout_seconds: timeout,
            }))
            .await;
        let mut analyzed: Value = match serde_json::from_str(&analyzed_text) {
            Ok(value) => value,
            Err(_) => {
                return watch_error_detail(
                    "invalid_watch_analyze_response",
                    Some(&session_id),
                    "capture state is preserved for retry",
                );
            }
        };
        if analyzed["status"] != "success" {
            analyzed["session_id"] = json!(session_id);
            analyzed["video_path"] = json!(video_path);
            analyzed["capture"] = json!(stopped["result"]);
            return analyzed.to_string();
        }
        analyzed["result"]["capture"] = json!({
            "session_id": session_id,
            "video_path": video_path,
            "frames": stopped["result"]["frames"],
            "bytes": stopped["result"]["bytes"],
            "fps": stopped["result"]["fps"],
            "duration_real": stopped["result"]["duration_real"],
            "truncated": stopped["result"]["truncated"],
            "audio": false
        });
        analyzed.to_string()
    }

    #[tool(
        description = "Classify the screen as secure, protected, black or visible using dumpsys window/activity/SurfaceFlinger metadata plus PNG pixel statistics; a missing flag is reported as unknown, never false"
    )]
    async fn phone_screen_security(
        &self,
        Parameters(params): Parameters<ScreenSecurityParams>,
    ) -> String {
        let limit = bounded_security_frames(params.max_frames);
        let paths = match security_frame_paths(
            params.images.as_deref(),
            params.frames_dir.as_deref(),
            limit,
        ) {
            Ok(paths) => paths,
            Err(error) => return error_result(&error),
        };
        let mut frames: Vec<SecurityFrame> = paths.into_iter().map(SecurityFrame::Path).collect();
        let mut source_invalid = None;
        if frames.is_empty() {
            match self.adb_bytes(&["exec-out", "screencap", "-p"]) {
                Ok(bytes) if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG") => {
                    frames.push(SecurityFrame::Bytes(bytes));
                }
                Ok(bytes) => {
                    source_invalid = Some(format!(
                        "screencap returned no usable image ({} bytes)",
                        bytes.len()
                    ));
                }
                Err(error) => source_invalid = Some(format!("screencap failed: {}", error)),
            }
        }
        let report = self.build_security_report(&frames, source_invalid);
        ok_result(report.to_json())
    }

    // ---- v1.0.0 Power Tools (20 new capabilities; 89 tools total) -----------

    #[tool(
        description = "Execute a phone action (tap, double_tap, long_press, type, swipe, drag, key, key_combo, open_app, open_url, back, home, delay), wait, and return the fresh observation (and optional resized/SoM screenshot) in one MCP round-trip"
    )]
    async fn phone_act_and_observe(
        &self,
        Parameters(params): Parameters<ActAndObserveParams>,
    ) -> String {
        let started = Instant::now();
        let act = params.action.trim().to_ascii_lowercase();
        let needs_gate = !matches!(act.as_str(), "open_app" | "open_url" | "delay");
        if needs_gate && let Err(e) = self.gate_input(&act) {
            return error_result(&e);
        }

        let action_result: Result<Value, String> = match act.as_str() {
            "tap" | "double_tap" | "long_press" => {
                match self.resolve_target_ex(
                    params.index,
                    params.text.clone(),
                    params.resource_id.clone(),
                    params.x,
                    params.y,
                    params.observation_generation,
                ) {
                    Ok((px, py)) => match act.as_str() {
                        "long_press" => {
                            let dur = params.duration_ms.unwrap_or(800).max(100);
                            self.shell(&format!("input swipe {} {} {} {} {}", px, py, px, py, dur))
                                .map(|_| json!({"action": "long_press", "x": px, "y": py, "duration_ms": dur}))
                        }
                        "double_tap" => {
                            let first = self.shell(&format!("input tap {} {}", px, py));
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            first
                                .and_then(|_| self.shell(&format!("input tap {} {}", px, py)))
                                .map(|_| json!({"action": "double_tap", "x": px, "y": py}))
                        }
                        _ => self
                            .shell(&format!("input tap {} {}", px, py))
                            .map(|_| json!({"action": "tap", "x": px, "y": py})),
                    },
                    Err(e) => Err(e),
                }
            }
            "type" => {
                let mut tapped = None;
                if params.index.is_some()
                    || params.text.is_some()
                    || params.resource_id.is_some()
                    || (params.x.is_some() && params.y.is_some())
                {
                    match self.resolve_target_ex(
                        params.index,
                        params.text.clone(),
                        params.resource_id.clone(),
                        params.x,
                        params.y,
                        params.observation_generation,
                    ) {
                        Ok((px, py)) => {
                            if let Err(e) = self.shell(&format!("input tap {} {}", px, py)) {
                                return error_result(&e);
                            }
                            tapped = Some((px, py));
                            tokio::time::sleep(Duration::from_millis(120)).await;
                        }
                        Err(e) => return error_result(&e),
                    }
                }
                if params.clear_existing {
                    let _ =
                        self.shell("input keycombination 113 29 2>/dev/null; input keyevent 67");
                }
                let val = params.input_text.clone().unwrap_or_default();
                let res = if val.is_empty() {
                    Ok(String::new())
                } else {
                    self.shell(&format!("cmd clipboard set {}", shell_quote(&val)))
                        .and_then(|_| self.shell("input keyevent 279"))
                };
                if res.is_ok() {
                    if params.press_enter {
                        let _ = self.shell("input keyevent 66");
                    }
                    if params.hide_keyboard {
                        let _ = self.shell("input keyevent 111");
                    }
                }
                res.map(
                    |_| json!({"action": "type", "chars": val.chars().count(), "tapped": tapped}),
                )
            }
            "swipe" | "drag" => {
                let dur = params
                    .duration_ms
                    .unwrap_or(if act == "drag" { 500 } else { 250 })
                    .max(50);
                let (sx, sy, ex, ey) = if let (Some(a), Some(b), Some(c), Some(d)) =
                    (params.x, params.y, params.end_x, params.end_y)
                {
                    (a, b, c, d)
                } else {
                    let (w, h) = self.screen_size();
                    let dist = match params.distance.as_deref() {
                        Some("short") => 300,
                        Some("long") => 1000,
                        _ => 600,
                    };
                    match params.direction.as_deref().unwrap_or("up") {
                        "down" => (w / 2, h / 3, w / 2, h / 3 + dist),
                        "left" => (w * 3 / 4, h / 2, w * 3 / 4 - dist, h / 2),
                        "right" => (w / 4, h / 2, w / 4 + dist, h / 2),
                        _ => (w / 2, h * 2 / 3, w / 2, h * 2 / 3 - dist),
                    }
                };
                self.shell(&format!("input swipe {} {} {} {} {}", sx, sy, ex, ey, dur))
                    .map(|_| json!({"action": act, "from": [sx, sy], "to": [ex, ey]}))
            }
            "key" | "press_key" => {
                let k = params.key.clone().unwrap_or_default();
                match key_code(&k) {
                    Some(c) => self
                        .shell(&format!("input keyevent {}", c))
                        .map(|_| json!({"action": "key", "key": k, "keycode": c})),
                    None => Err(format!("unsupported key: {}", k)),
                }
            }
            "key_combo" => {
                let keys = params.keys.clone().unwrap_or_default();
                let mut codes = Vec::new();
                for k in &keys {
                    match key_code(k) {
                        Some(c) => codes.push(c.to_string()),
                        None => return error_result(&format!("unsupported key: {}", k)),
                    }
                }
                if codes.is_empty() {
                    Err("keys is required for key_combo".to_string())
                } else {
                    self.shell(&format!("input keycombination {}", codes.join(" ")))
                        .map(|_| json!({"action": "key_combo", "keys": keys}))
                }
            }
            "back" => self
                .shell("input keyevent 4")
                .map(|_| json!({"action": "back"})),
            "home" => self
                .shell("input keyevent 3")
                .map(|_| json!({"action": "home"})),
            "open_app" => {
                let app = params.app_name.clone().unwrap_or_default();
                let pkgs = self.installed_packages(true).unwrap_or_default();
                match parsers::resolve_app_package(&app, &pkgs).0 {
                    Some(pkg) => self
                        .shell(&format!(
                            "monkey -p {} -c android.intent.category.LAUNCHER 1",
                            shell_quote(&pkg)
                        ))
                        .map(|_| json!({"action": "open_app", "package": pkg})),
                    None => Err(format!("could not resolve app '{}'", app)),
                }
            }
            "open_url" => {
                let url = params.url.clone().unwrap_or_default();
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    Err("url must start with http:// or https://".to_string())
                } else {
                    self.shell(&format!(
                        "am start -a android.intent.action.VIEW -d {}",
                        shell_quote(&url)
                    ))
                    .map(|_| json!({"action": "open_url", "url": url}))
                }
            }
            "delay" => Ok(json!({"action": "delay"})),
            other => Err(format!("unsupported action '{}'", other)),
        };

        let act_json = match action_result {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let wait_ms = params.wait_ms.unwrap_or(180).min(10_000);
        if wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        let mode = params.observe_mode.as_deref().unwrap_or("auto");
        let obs = match self.observe_core(
            mode,
            params.filter_interactive_only,
            params.include_resource_ids,
            params.diff_only,
            params.include_screenshot,
            params.include_som,
            params.max_width,
            false,
        ) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let lat = started.elapsed().as_millis() as u64;
        self.record_action("act_and_observe", lat);
        ok_result(json!({
            "action": act_json,
            "observation": obs,
            "total_latency_ms": lat
        }))
    }

    #[tool(
        description = "Ultra-fast ~200ms UI observation via Android View Hierarchy (`dumpsys activity top`) with automatic uiautomator fallback and optional diff_only"
    )]
    async fn phone_observe_fast(
        &self,
        Parameters(params): Parameters<ObserveFastParams>,
    ) -> String {
        let mode = if params.fallback_to_uiautomator {
            "auto"
        } else {
            "fast"
        };
        match self.observe_core(
            mode,
            params.filter_interactive_only,
            params.include_resource_ids,
            params.diff_only,
            false,
            false,
            None,
            false,
        ) {
            Ok(payload) => ok_result(payload),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Query cached or freshly observed UI elements by text, exact_text, desc, resource_id, class, regex, clickable, editable, scrollable, or enabled"
    )]
    async fn phone_find_elements(
        &self,
        Parameters(params): Parameters<FindElementsParams>,
    ) -> String {
        let need_refresh = params.refresh
            || self
                .inner
                .elements
                .lock()
                .map(|g| g.is_empty())
                .unwrap_or(true);
        if need_refresh {
            let mode = params.mode.as_deref().unwrap_or("auto");
            if let Err(e) = self.observe_core(mode, false, true, false, false, false, None, false) {
                return error_result(&e);
            }
        }
        let nodes = self.inner.elements.lock().unwrap().clone();
        let query = ElementQuery {
            text: params.text.as_deref(),
            exact_text: params.exact_text.as_deref(),
            desc: params.desc.as_deref(),
            resource_id: params.resource_id.as_deref(),
            class: params.class.as_deref(),
            regex: params.regex.as_deref(),
            clickable: params.clickable,
            editable: params.editable,
            scrollable: params.scrollable,
            enabled: params.enabled,
            limit: params.limit.unwrap_or(50),
        };
        match find_elements(&nodes, &query) {
            Ok(matches) => ok_result(json!({
                "observation_generation": self.inner.generation.load(Ordering::SeqCst),
                "total_elements": nodes.len(),
                "count": matches.len(),
                "matches": matches
            })),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Find text on screen via local Tesseract OCR (substring or regex) and tap its center coordinates (or return coordinates with dry_run)"
    )]
    async fn phone_tap_ocr(&self, Parameters(params): Parameters<TapOcrParams>) -> String {
        if !params.dry_run
            && let Err(e) = self.gate_input("tap_ocr")
        {
            return error_result(&e);
        }
        let threshold = params.min_confidence.unwrap_or(20);
        let (image_path, boxes) = match self.ocr_capture_and_read(params.image_path, threshold) {
            Ok(v) => v,
            Err(e) => return e.to_json().to_string(),
        };
        let mut matched: Vec<&OcrBox> = Vec::new();
        if params.regex {
            let re = match Regex::new(&params.text) {
                Ok(r) => r,
                Err(e) => return error_result(&format!("invalid regex '{}': {}", params.text, e)),
            };
            for b in &boxes {
                if re.is_match(&b.text) {
                    matched.push(b);
                }
            }
        } else {
            let needle = params.text.to_lowercase();
            for b in &boxes {
                if b.text.to_lowercase().contains(&needle) {
                    matched.push(b);
                }
            }
        }
        if matched.is_empty() {
            return error_result(&format!(
                "OCR found no match for '{}' across {} word boxes",
                params.text,
                boxes.len()
            ));
        }
        let occ = params.occurrence.unwrap_or(1).max(1);
        if occ > matched.len() {
            return error_result(&format!(
                "occurrence {} out of range ({} OCR matches)",
                occ,
                matched.len()
            ));
        }
        let chosen = matched[occ - 1];
        let cx = chosen.left + chosen.width / 2;
        let cy = chosen.top + chosen.height / 2;
        if params.dry_run {
            return ok_result(json!({
                "dry_run": true,
                "matched_text": chosen.text,
                "confidence": chosen.confidence,
                "x": cx,
                "y": cy,
                "bounds": [chosen.left, chosen.top, chosen.left + chosen.width, chosen.top + chosen.height],
                "total_matches": matched.len(),
                "image_path": image_path
            }));
        }
        let start = Instant::now();
        match self.shell(&format!("input tap {} {}", cx, cy)) {
            Ok(_) => {
                let lat = start.elapsed().as_millis() as u64;
                self.record_action_detail(
                    "tap_ocr",
                    lat,
                    json!({"x": cx, "y": cy, "matched_text": chosen.text}),
                );
                ok_result(json!({
                    "action": "tap_ocr",
                    "matched_text": chosen.text,
                    "confidence": chosen.confidence,
                    "x": cx,
                    "y": cy,
                    "total_matches": matched.len(),
                    "latency_ms": lat
                }))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Read active Android notifications with structured title/body, clearable/ongoing flags, and auto-extracted OTP codes and currency amounts"
    )]
    async fn phone_get_notifications(
        &self,
        Parameters(params): Parameters<NotificationsParams>,
    ) -> String {
        let dump = match self
            .shell_raw("dumpsys notification --noredact")
            .or_else(|_| self.shell_raw("dumpsys notification"))
        {
            Ok(out) => out.stdout,
            Err(e) => return error_result(&e),
        };
        let items = parsers::parse_notifications(
            &dump,
            params.package.as_deref(),
            params.filter.as_deref(),
            params.include_ongoing,
            params.limit,
        );
        ok_result(json!({
            "count": items.len(),
            "notifications": items
        }))
    }

    #[tool(description = "Clear all clearable notifications or cancel one notification by key")]
    async fn phone_clear_notifications(
        &self,
        Parameters(params): Parameters<ClearNotificationsParams>,
    ) -> String {
        let cmd = match params
            .key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(key) => format!("cmd notification cancel {}", shell_quote(key)),
            None => "cmd notification cancel_all".to_string(),
        };
        match self.shell(&cmd) {
            Ok(out) => ok_result(json!({
                "cleared": true,
                "key": params.key,
                "output": out
            })),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Query any Android ContentProvider URI (SMS, call log, contacts, media, settings) with multi-line-safe structured parsing"
    )]
    async fn phone_content_query(
        &self,
        Parameters(params): Parameters<ContentQueryParams>,
    ) -> String {
        let uri = params.uri.trim();
        if !uri.starts_with("content://") {
            return error_result("uri must start with content://");
        }
        let mut cmd = format!("content query --uri {}", shell_quote(uri));
        let proj_keys: Vec<String> = params.projection.clone().unwrap_or_default();
        if !proj_keys.is_empty() {
            cmd.push_str(&format!(
                " --projection {}",
                shell_quote(&proj_keys.join(":"))
            ));
        }
        if let Some(w) = &params.where_clause
            && !w.trim().is_empty()
        {
            cmd.push_str(&format!(" --where {}", shell_quote(w.trim())));
        }
        if let Some(s) = &params.sort
            && !s.trim().is_empty()
        {
            cmd.push_str(&format!(" --sort {}", shell_quote(s.trim())));
        }
        let raw = match self.shell(&cmd) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let key_refs: Vec<&str> = proj_keys.iter().map(String::as_str).collect();
        let rows = parsers::parse_content_query(&raw, &key_refs, params.limit.clamp(1, 500));
        ok_result(json!({
            "uri": uri,
            "count": rows.len(),
            "rows": rows
        }))
    }

    #[tool(
        description = "Return rich parallel device telemetry (model, Android version, battery, RAM, /data storage, Wi-Fi IP/SSID, display geometry, uptime, foreground app)"
    )]
    async fn phone_device_info(&self) -> String {
        let started = Instant::now();
        let serial = self
            .resolve_serial()
            .unwrap_or_else(|_| self.current_serial());
        // Exact 7-line props order expected by `parsers::parse_device_info`:
        // 0:model, 1:manufacturer, 2:release, 3:sdk, 4:abi, 5:security_patch, 6:gsm.operator.alpha
        let cmds = [
            "getprop ro.product.model; getprop ro.product.manufacturer; getprop ro.build.version.release; getprop ro.build.version.sdk; getprop ro.product.cpu.abi; getprop ro.build.version.security_patch; getprop gsm.operator.alpha",
            "dumpsys battery",
            "head -n 8 /proc/meminfo",
            "df -k /data",
            "ip addr show wlan0 2>/dev/null; dumpsys wifi 2>/dev/null | grep -m1 'SSID:'",
            "wm size; wm density",
            "cat /proc/uptime",
        ];
        let results = match self.shell_parallel(&cmds, Duration::from_secs(10)) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let get = |i: usize| -> String {
            results
                .get(i)
                .and_then(|r| r.as_ref().ok())
                .map(|o| o.stdout.clone())
                .unwrap_or_default()
        };
        let mut info = parsers::parse_device_info(
            &get(0),
            &get(1),
            &get(2),
            &get(3),
            &get(4),
            &get(5),
            &get(6),
        );
        info["serial"] = json!(serial);
        info["foreground_app"] = json!(self.foreground_package());
        info["latency_ms"] = json!(started.elapsed().as_millis() as u64);
        ok_result(info)
    }

    #[tool(
        description = "Inspect an installed Android app (version, UID, running PIDs, launcher activity, APK path, granted permissions) by package or alias"
    )]
    async fn phone_app_info(&self, Parameters(params): Parameters<AppInfoParams>) -> String {
        let all_pkgs = self.installed_packages(true).unwrap_or_default();
        let (resolved, suggestions) = parsers::resolve_app_package(&params.app_name, &all_pkgs);
        let package = match resolved {
            Some(p) => p,
            None => {
                return json!({
                    "status": "error",
                    "message": format!("could not resolve app '{}'", params.app_name),
                    "suggestions": suggestions
                })
                .to_string();
            }
        };
        let q = shell_quote(&package);
        let c0 = format!("dumpsys package {}", q);
        let c1 = format!("pidof {}", q);
        let c2 = format!("cmd package resolve-activity --brief {}", q);
        let batch = match self.shell_parallel(&[&c0, &c1, &c2], Duration::from_secs(12)) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let get = |i: usize| -> String {
            batch
                .get(i)
                .and_then(|r| r.as_ref().ok())
                .map(|o| o.stdout.clone())
                .unwrap_or_default()
        };
        let info = parsers::parse_app_info(&package, &get(0), &get(1), &get(2));
        ok_result(info)
    }

    #[tool(
        description = "Search cached installed Android packages (third-party or all system+user) with substring or regex filtering"
    )]
    async fn phone_list_packages(
        &self,
        Parameters(params): Parameters<ListPackagesParams>,
    ) -> String {
        let mut pkgs = match self.installed_packages(params.include_system) {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let total = pkgs.len();
        if let Some(filter) = &params.filter
            && !filter.trim().is_empty()
        {
            if params.regex {
                let re = match Regex::new(filter) {
                    Ok(r) => r,
                    Err(e) => return error_result(&format!("invalid regex '{}': {}", filter, e)),
                };
                pkgs.retain(|p| re.is_match(p));
            } else {
                let needle = filter.trim().to_ascii_lowercase();
                pkgs.retain(|p| p.to_ascii_lowercase().contains(&needle));
            }
        }
        let matched = pkgs.len();
        let cap = params.limit.clamp(1, 2000);
        pkgs.truncate(cap);
        ok_result(json!({
            "include_system": params.include_system,
            "total_installed": total,
            "matched": matched,
            "count": pkgs.len(),
            "packages": pkgs
        }))
    }

    #[tool(
        description = "Manage ADB TCP port forwarding (add, list, remove, remove_all) directly over native ADB TCP"
    )]
    async fn phone_port_forward(
        &self,
        Parameters(params): Parameters<PortForwardParams>,
    ) -> String {
        let serial = match self.resolve_serial() {
            Ok(s) => s,
            Err(e) => return error_result(&e),
        };
        let prefix = if serial.is_empty() {
            "host".to_string()
        } else {
            format!("host-serial:{}", serial)
        };
        let act = params.action.trim().to_ascii_lowercase();
        let req = match act.as_str() {
            "list" => format!("{}:list-forward", prefix),
            "add" => {
                let (Some(local), Some(remote)) =
                    (params.local.as_deref(), params.remote.as_deref())
                else {
                    return error_result("local and remote specs are required for action='add'");
                };
                format!("{}:forward:{};{}", prefix, local.trim(), remote.trim())
            }
            "remove" => {
                let Some(local) = params.local.as_deref() else {
                    return error_result("local spec is required for action='remove'");
                };
                format!("{}:killforward:{}", prefix, local.trim())
            }
            "remove_all" => format!("{}:killforward-all", prefix),
            other => {
                return error_result(&format!(
                    "unsupported action '{}' (allowed: add, list, remove, remove_all)",
                    other
                ));
            }
        };
        match self
            .inner
            .adb_client
            .host_command(&req, Duration::from_secs(5))
        {
            Ok(out) => {
                let rules: Vec<&str> = out
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                ok_result(json!({
                    "action": act,
                    "serial": serial,
                    "rules": rules,
                    "output": out.trim()
                }))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Manage ADB reverse TCP port forwarding (add, list, remove, remove_all) directly over native ADB TCP"
    )]
    async fn phone_port_reverse(
        &self,
        Parameters(params): Parameters<PortReverseParams>,
    ) -> String {
        let serial = match self.resolve_serial() {
            Ok(s) => s,
            Err(e) => return error_result(&e),
        };
        let act = params.action.trim().to_ascii_lowercase();
        let req = match act.as_str() {
            "list" => "reverse:list-forward".to_string(),
            "add" => {
                let (Some(remote), Some(local)) =
                    (params.remote.as_deref(), params.local.as_deref())
                else {
                    return error_result("remote and local specs are required for action='add'");
                };
                format!("reverse:forward:{};{}", remote.trim(), local.trim())
            }
            "remove" => {
                let Some(remote) = params.remote.as_deref() else {
                    return error_result("remote spec is required for action='remove'");
                };
                format!("reverse:killforward:{}", remote.trim())
            }
            "remove_all" => "reverse:killforward-all".to_string(),
            other => {
                return error_result(&format!(
                    "unsupported action '{}' (allowed: add, list, remove, remove_all)",
                    other
                ));
            }
        };
        match self
            .inner
            .adb_client
            .device_command(&serial, &req, Duration::from_secs(5))
        {
            Ok(out) => {
                let rules: Vec<&str> = out
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                ok_result(json!({
                    "action": act,
                    "serial": serial,
                    "rules": rules,
                    "output": out.trim()
                }))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Send an Android broadcast intent (`am broadcast`) with optional component, data URI, and typed extras"
    )]
    async fn phone_broadcast(&self, Parameters(params): Parameters<BroadcastParams>) -> String {
        if params.action.trim().is_empty() {
            return error_result("action is required");
        }
        let mut cmd = format!("am broadcast -a {}", shell_quote(params.action.trim()));
        if let Some(comp) = &params.component
            && !comp.trim().is_empty()
        {
            cmd.push_str(&format!(" -n {}", shell_quote(comp.trim())));
        }
        if let Some(uri) = &params.uri
            && !uri.trim().is_empty()
        {
            cmd.push_str(&format!(" -d {}", shell_quote(uri.trim())));
        }
        if let Some(extras) = &params.extras {
            for (k, v) in extras {
                match v {
                    Value::Bool(b) => cmd.push_str(&format!(
                        " --ez {} {}",
                        shell_quote(k),
                        if *b { "true" } else { "false" }
                    )),
                    Value::Number(n) if n.is_i64() => cmd.push_str(&format!(
                        " --ei {} {}",
                        shell_quote(k),
                        n.as_i64().unwrap_or(0)
                    )),
                    Value::String(s) => {
                        cmd.push_str(&format!(" --es {} {}", shell_quote(k), shell_quote(s)))
                    }
                    other => cmd.push_str(&format!(
                        " --es {} {}",
                        shell_quote(k),
                        shell_quote(&other.to_string())
                    )),
                }
            }
        }
        match self.shell(&cmd) {
            Ok(out) => ok_result(json!({"action": params.action, "output": out})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Inspect active media sessions or control playback and audio stream volume (status, play, pause, play_pause, next, previous, stop, mute, volume_up, volume_down, set_volume)"
    )]
    async fn phone_media_control(
        &self,
        Parameters(params): Parameters<MediaControlParams>,
    ) -> String {
        let act = params.action.trim().to_ascii_lowercase();
        if act == "status" {
            let dump = match self.shell_raw("dumpsys media_session") {
                Ok(out) => out.stdout,
                Err(e) => return error_result(&e),
            };
            let sessions = parsers::parse_media_sessions(&dump);
            return ok_result(json!({
                "action": "status",
                "count": sessions.len(),
                "sessions": sessions
            }));
        }
        if act == "set_volume" {
            let Some(vol) = params.volume else {
                return error_result("volume (0..=15) is required for set_volume");
            };
            let stream_id = match params
                .stream
                .as_deref()
                .unwrap_or("music")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "voice" | "call" => 0,
                "system" => 1,
                "ring" => 2,
                "alarm" => 4,
                "notification" => 5,
                _ => 3,
            };
            let clamped = vol.clamp(0, 15);
            let cmd = format!(
                "cmd media_session volume --stream {} --set {}",
                stream_id, clamped
            );
            return match self.shell(&cmd) {
                Ok(out) => ok_result(json!({
                    "action": "set_volume",
                    "stream": stream_id,
                    "volume": clamped,
                    "output": out
                })),
                Err(e) => error_result(&e),
            };
        }
        let code = match act.as_str() {
            "play" => 126,
            "pause" => 127,
            "play_pause" => 85,
            "next" => 87,
            "previous" | "prev" => 88,
            "stop" => 86,
            "mute" => 164,
            "volume_up" => 24,
            "volume_down" => 25,
            other => return error_result(&format!("unsupported media action '{}'", other)),
        };
        match self.shell(&format!("input keyevent {}", code)) {
            Ok(_) => ok_result(json!({"action": act, "keycode": code})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Wait until the screen changes from its current baseline (fast View Hierarchy fingerprint, uiautomator, or pure-Rust visual pixel diff)"
    )]
    async fn phone_wait_for_change(
        &self,
        Parameters(params): Parameters<WaitForChangeParams>,
    ) -> String {
        let started = Instant::now();
        let timeout = bounded_timeout(params.timeout_ms);
        let poll = bounded_poll(params.poll_interval_ms);
        let method = params
            .method
            .as_deref()
            .unwrap_or("fast")
            .trim()
            .to_ascii_lowercase();
        let mut polls = 0u32;

        if method == "visual" {
            let threshold = params.visual_threshold.unwrap_or(0.02).clamp(0.001, 1.0);
            let baseline = match self
                .adb_bytes(&["exec-out", "screencap", "-p"])
                .and_then(|b| image::decode_png_rgba(&b))
            {
                Ok(img) => img,
                Err(e) => return error_result(&format!("visual baseline screencap failed: {}", e)),
            };
            loop {
                tokio::time::sleep(poll).await;
                polls += 1;
                let cur = match self
                    .adb_bytes(&["exec-out", "screencap", "-p"])
                    .and_then(|b| image::decode_png_rgba(&b))
                {
                    Ok(img) => img,
                    Err(e) => return error_result(&format!("visual poll screencap failed: {}", e)),
                };
                let (mean_diff, changed_ratio) = image::frame_diff_score(&baseline, &cur);
                if mean_diff >= threshold {
                    return ok_result(json!({
                        "changed": true,
                        "method": "visual_pixel_diff",
                        "mean_diff": mean_diff,
                        "changed_ratio": changed_ratio,
                        "polls": polls,
                        "elapsed_ms": started.elapsed().as_millis() as u64
                    }));
                }
                if started.elapsed() >= timeout {
                    return ok_result(json!({
                        "changed": false,
                        "method": "visual_pixel_diff",
                        "mean_diff": mean_diff,
                        "polls": polls,
                        "elapsed_ms": started.elapsed().as_millis() as u64
                    }));
                }
            }
        }

        let probe_fp = || -> u64 {
            if method == "uiautomator" {
                dom_fingerprint(&Self::parse_nodes(&self.dump_xml().unwrap_or_default()))
            } else {
                match self.observe_fast_nodes() {
                    Ok((_, nodes)) if !nodes.is_empty() => dom_fingerprint(&nodes),
                    _ => dom_fingerprint(&Self::parse_nodes(&self.dump_xml().unwrap_or_default())),
                }
            }
        };
        let baseline = probe_fp();
        loop {
            tokio::time::sleep(poll).await;
            polls += 1;
            let cur = probe_fp();
            if cur != baseline {
                return ok_result(json!({
                    "changed": true,
                    "method": if method == "uiautomator" { "uiautomator_fingerprint" } else { "view_hierarchy_fingerprint" },
                    "before": format!("{:016x}", baseline),
                    "after": format!("{:016x}", cur),
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            if started.elapsed() >= timeout {
                return ok_result(json!({
                    "changed": false,
                    "method": if method == "uiautomator" { "uiautomator_fingerprint" } else { "view_hierarchy_fingerprint" },
                    "fingerprint": format!("{:016x}", cur),
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
        }
    }

    #[tool(
        description = "Execute up to 32 ADB shell commands in parallel (default) or sequentially over pooled persistent TCP workers"
    )]
    async fn phone_shell_batch(&self, Parameters(params): Parameters<ShellBatchParams>) -> String {
        if params.commands.is_empty() {
            return error_result("commands list cannot be empty");
        }
        if params.commands.len() > 32 {
            return error_result("commands list exceeds maximum of 32 commands");
        }
        let started = Instant::now();
        let timeout =
            Duration::from_millis(params.timeout_ms.unwrap_or(15_000).clamp(500, 120_000));
        let mut results = Vec::with_capacity(params.commands.len());

        if params.parallel {
            let cmd_refs: Vec<&str> = params.commands.iter().map(String::as_str).collect();
            let batch = match self.shell_parallel(&cmd_refs, timeout) {
                Ok(v) => v,
                Err(e) => return error_result(&e),
            };
            for (cmd, res) in params.commands.iter().zip(batch.into_iter()) {
                match res {
                    Ok(out) => results.push(json!({
                        "command": cmd,
                        "ok": out.exit_code == 0,
                        "exit_code": out.exit_code,
                        "output": out.combined_trimmed(),
                        "via_persistent": out.via_persistent
                    })),
                    Err(e) => results.push(json!({
                        "command": cmd,
                        "ok": false,
                        "error": e
                    })),
                }
            }
        } else {
            for cmd in &params.commands {
                match self.shell_v2_raw(cmd, timeout) {
                    Ok(out) => {
                        let ok = out.exit_code == 0;
                        results.push(json!({
                            "command": cmd,
                            "ok": ok,
                            "exit_code": out.exit_code,
                            "output": out.combined_trimmed(),
                            "stderr": out.stderr.trim_end()
                        }));
                        if !ok && params.stop_on_error {
                            break;
                        }
                    }
                    Err(e) => {
                        results.push(json!({"command": cmd, "ok": false, "error": e}));
                        if params.stop_on_error {
                            break;
                        }
                    }
                }
            }
        }
        ok_result(json!({
            "count": results.len(),
            "parallel": params.parallel,
            "latency_ms": started.elapsed().as_millis() as u64,
            "results": results
        }))
    }

    #[tool(
        description = "Fast native ADB sync/file operations on the device: stat, list, exists, read_text, write_text, mkdir, rm, mv, cp"
    )]
    async fn phone_file_ops(&self, Parameters(params): Parameters<FileOpsParams>) -> String {
        let serial = match self.resolve_serial() {
            Ok(s) => s,
            Err(e) => return error_result(&e),
        };
        let path = params.path.trim();
        if path.is_empty() {
            return error_result("path is required");
        }
        let op = params.op.trim().to_ascii_lowercase();
        let timeout = Duration::from_secs(15);
        match op.as_str() {
            "stat" => match self.inner.adb_client.sync_stat(&serial, path, timeout) {
                Ok(e) => ok_result(json!({
                    "op": "stat",
                    "path": path,
                    "exists": e.exists(),
                    "is_dir": e.is_dir(),
                    "is_file": e.is_file(),
                    "is_symlink": e.is_symlink(),
                    "mode": format!("{:o}", e.mode),
                    "size": e.size,
                    "mtime": e.mtime
                })),
                Err(e) => error_result(&e),
            },
            "exists" => match self.inner.adb_client.sync_stat(&serial, path, timeout) {
                Ok(e) => ok_result(json!({
                    "op": "exists",
                    "path": path,
                    "exists": e.exists(),
                    "is_dir": e.is_dir(),
                    "is_file": e.is_file()
                })),
                Err(e) => error_result(&e),
            },
            "list" => match self.inner.adb_client.sync_list(&serial, path, timeout) {
                Ok(entries) => {
                    let items: Vec<Value> = entries
                        .iter()
                        .map(|e| {
                            json!({
                                "name": e.name,
                                "is_dir": e.is_dir(),
                                "is_file": e.is_file(),
                                "is_symlink": e.is_symlink(),
                                "size": e.size,
                                "mtime": e.mtime
                            })
                        })
                        .collect();
                    ok_result(json!({
                        "op": "list",
                        "path": path,
                        "count": items.len(),
                        "entries": items
                    }))
                }
                Err(e) => error_result(&e),
            },
            "read_text" => match self
                .inner
                .adb_client
                .sync_pull_bytes(&serial, path, timeout)
            {
                Ok(bytes) => {
                    let max_b = params.max_bytes.unwrap_or(65_536).clamp(1, 2_000_000);
                    let truncated = bytes.len() > max_b;
                    let slice = if truncated {
                        &bytes[..max_b]
                    } else {
                        &bytes[..]
                    };
                    ok_result(json!({
                        "op": "read_text",
                        "path": path,
                        "bytes": bytes.len(),
                        "truncated": truncated,
                        "content": String::from_utf8_lossy(slice)
                    }))
                }
                Err(e) => error_result(&e),
            },
            "write_text" => {
                let Some(content) = params.content.as_deref() else {
                    return error_result("content is required for op='write_text'");
                };
                match self.inner.adb_client.sync_push_bytes(
                    &serial,
                    path,
                    content.as_bytes(),
                    0o100644,
                    timeout,
                ) {
                    Ok(written) => ok_result(json!({
                        "op": "write_text",
                        "path": path,
                        "bytes": written
                    })),
                    Err(e) => error_result(&e),
                }
            }
            "mkdir" => match self.shell(&format!("mkdir -p {}", shell_quote(path))) {
                Ok(_) => ok_result(json!({"op": "mkdir", "path": path, "ok": true})),
                Err(e) => error_result(&e),
            },
            "rm" => {
                let flag = if params.recursive { "-rf" } else { "-f" };
                match self.shell(&format!("rm {} {}", flag, shell_quote(path))) {
                    Ok(_) => ok_result(json!({"op": "rm", "path": path, "ok": true})),
                    Err(e) => error_result(&e),
                }
            }
            "mv" | "cp" => {
                let Some(dest) = params
                    .dest
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return error_result("dest is required for mv/cp");
                };
                let cmd = if op == "cp" && params.recursive {
                    format!("cp -r {} {}", shell_quote(path), shell_quote(dest))
                } else {
                    format!("{} {} {}", op, shell_quote(path), shell_quote(dest))
                };
                match self.shell(&cmd) {
                    Ok(_) => ok_result(json!({"op": op, "path": path, "dest": dest, "ok": true})),
                    Err(e) => error_result(&e),
                }
            }
            other => error_result(&format!("unsupported file op '{}'", other)),
        }
    }

    #[tool(
        description = "Capture a screenshot as an MCP image block with optional pure-Rust downscaling (max_width), crop rectangle, and Set-of-Marks element overlay"
    )]
    async fn phone_screenshot(
        &self,
        Parameters(params): Parameters<TakeScreenshotV2Params>,
    ) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let (bytes, width, height, som_boxes, raw_bytes) = self
            .capture_processed_screenshot(
                params.include_som,
                params.refresh_dom,
                params.observe_mode.as_deref(),
                params.crop,
                params.max_width,
            )
            .map_err(|e| McpError::internal_error(e, None))?;
        let encoded = base64::prelude::BASE64_STANDARD.encode(&bytes);
        let meta = ok_result(json!({
            "width": width,
            "height": height,
            "bytes": bytes.len(),
            "raw_bytes": raw_bytes,
            "som_annotated": params.include_som,
            "som_boxes": som_boxes,
            "latency_ms": started.elapsed().as_millis() as u64
        }));
        Ok(CallToolResult::success(vec![
            ContentBlock::image(encoded, "image/png"),
            ContentBlock::text(meta),
        ]))
    }

    #[tool(
        description = "Send a simultaneous multi-key chord via Android `input keycombination` (e.g. [\"CTRL_LEFT\", \"A\"])"
    )]
    async fn phone_key_combo(&self, Parameters(params): Parameters<KeyComboParams>) -> String {
        if let Err(e) = self.gate_input("key_combo") {
            return error_result(&e);
        }
        if params.keys.is_empty() {
            return error_result("keys list cannot be empty");
        }
        let mut codes = Vec::with_capacity(params.keys.len());
        for k in &params.keys {
            match key_code(k) {
                Some(c) => codes.push(c.to_string()),
                None => return error_result(&format!("unsupported key: {}", k)),
            }
        }
        let start = Instant::now();
        match self.shell(&format!("input keycombination {}", codes.join(" "))) {
            Ok(_) => {
                let lat = start.elapsed().as_millis() as u64;
                self.record_action_detail(
                    "key_combo",
                    lat,
                    json!({"keys": params.keys, "keycodes": codes}),
                );
                ok_result(json!({
                    "action": "key_combo",
                    "keys": params.keys,
                    "keycodes": codes,
                    "latency_ms": lat
                }))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(
        description = "Run live non-destructive latency benchmarks on the connected device across native ADB TCP, persistent shell, View Hierarchy, screencap, and optional uiautomator"
    )]
    async fn phone_benchmark(&self, Parameters(params): Parameters<BenchmarkParams>) -> String {
        let iters = params.iterations.unwrap_or(3).clamp(1, 10) as usize;
        let bench = |mut f: Box<dyn FnMut() -> bool>| -> Value {
            let mut samples = Vec::with_capacity(iters);
            let mut ok_count = 0usize;
            for _ in 0..iters {
                let t0 = Instant::now();
                if f() {
                    ok_count += 1;
                }
                samples.push((t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0);
            }
            let mut sorted = samples.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let median = sorted[sorted.len() / 2];
            let avg = (samples.iter().sum::<f64>() / samples.len() as f64 * 100.0).round() / 100.0;
            json!({
                "ok": ok_count,
                "iterations": iters,
                "median_ms": median,
                "avg_ms": avg,
                "min_ms": sorted[0],
                "max_ms": sorted[sorted.len() - 1],
                "samples_ms": samples
            })
        };

        let devices_probe = bench(Box::new(|| {
            self.inner.adb_client.list_devices_fresh().is_ok()
        }));
        let shell_probe = bench(Box::new(|| self.shell_raw("echo ok").is_ok()));
        let policy_probe = bench(Box::new(|| self.shell_raw("dumpsys window policy").is_ok()));
        let fast_obs_probe = bench(Box::new(|| self.observe_fast_nodes().is_ok()));
        let screencap_probe = if params.include_screencap {
            Some(bench(Box::new(|| {
                self.adb_bytes(&["exec-out", "screencap", "-p"])
                    .map(|b| b.len() > 100)
                    .unwrap_or(false)
            })))
        } else {
            None
        };
        let uiautomator_probe = if params.include_uiautomator {
            Some(bench(Box::new(|| self.dump_xml().is_ok())))
        } else {
            None
        };

        ok_result(json!({
            "serial": self.resolve_serial().unwrap_or_default(),
            "iterations": iters,
            "probes": {
                "list_devices_tcp": devices_probe,
                "persistent_shell_echo": shell_probe,
                "window_policy_screen_state": policy_probe,
                "fast_view_hierarchy_observe": fast_obs_probe,
                "screencap_png_tcp": screencap_probe,
                "uiautomator_dump": uiautomator_probe,
            },
            "transport_stats": self.inner.adb_client.stats.snapshot()
        }))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let service = PhoneHarness::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn harness_with(elements: Vec<Element>, generation: u64) -> PhoneHarness {
        PhoneHarness {
            inner: Arc::new(InnerState {
                serial: Mutex::new("test-serial".to_string()),
                generation: AtomicU64::new(generation),
                elements: Mutex::new(elements),
                prev_elements: Mutex::new(Vec::new()),
                action_count: AtomicU64::new(0),
                latencies: Mutex::new(Vec::new()),
                recording_path: Mutex::new(None),
                trace_steps: Mutex::new(Vec::new()),
                screen_stop: Mutex::new(None),
                screen_dir: Mutex::new(None),
                screen_fps: Mutex::new(4.0),
                screen_output: Mutex::new(None),
                screen_handle: Mutex::new(None),
                screen_attempts: Arc::new(AtomicU64::new(0)),
                watch_sessions: Mutex::new(HashMap::new()),
                watch_seq: AtomicU64::new(0),
                adb_client: Arc::new(AdbClient::new()),
            }),
        }
    }

    fn element(text: &str, bounds: (i32, i32, i32, i32), clickable: bool) -> Element {
        Element {
            text: text.to_string(),
            desc: String::new(),
            class: "android.widget.TextView".to_string(),
            resource_id: String::new(),
            package: String::new(),
            bounds,
            clickable,
            editable: false,
            focusable: clickable,
            checked: false,
            scrollable: false,
            enabled: true,
            selected: false,
            password: false,
        }
    }

    #[test]
    fn unescape_xml_handles_numeric_and_named_entities() {
        assert_eq!(unescape_xml("a&#10;b&quot;c&amp;d"), "a\nb\"c&d");
        assert_eq!(unescape_xml("&lt;tag&gt;"), "<tag>");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("hello"), "'hello'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn key_code_maps_known_keys_and_rejects_unknown() {
        assert_eq!(key_code("home"), Some(3));
        assert_eq!(key_code("BACK"), Some(4));
        assert_eq!(key_code("Enter"), Some(66));
        assert_eq!(key_code("nonsense"), None);
    }

    #[test]
    fn bounds_center_returns_midpoint() {
        assert_eq!(bounds_center((10, 20, 110, 220)), (60, 120));
    }

    #[test]
    fn parse_nodes_reads_text_bounds_and_flags() {
        let xml = r#"<hierarchy><node text="Send" class="android.widget.Button" bounds="[10,20][110,220]" clickable="true" editable="false" focusable="true" checked="false"/><node text="Label" class="android.widget.TextView" bounds="[0,0][50,50]"/></hierarchy>"#;
        let nodes = PhoneHarness::parse_nodes(xml);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].text, "Send");
        assert_eq!(nodes[0].bounds, (10, 20, 110, 220));
        assert!(nodes[0].clickable);
        assert!(!nodes[0].editable);
        assert!(!nodes[1].clickable);
    }

    #[test]
    fn compact_dom_filters_non_interactive_nodes() {
        let nodes = vec![
            element("Button", (0, 0, 100, 100), true),
            element("Label", (0, 100, 100, 200), false),
        ];
        let all = PhoneHarness::compact_dom(&nodes, false);
        let interactive = PhoneHarness::compact_dom(&nodes, true);
        assert!(all.contains("Label"));
        assert!(!interactive.contains("Label"));
        assert!(interactive.contains("[1] TextView \"Button\""));
    }

    #[test]
    fn indexed_action_requires_matching_generation() {
        let harness = harness_with(vec![element("OK", (10, 10, 90, 90), true)], 7);
        assert!(
            harness
                .resolve_target(Some(1), None, None, None, Some(6))
                .is_err()
        );
        assert_eq!(
            harness
                .resolve_target(Some(1), None, None, None, Some(7))
                .unwrap(),
            (50, 50)
        );
    }

    #[test]
    fn text_and_coordinate_selectors_need_no_generation() {
        let harness = harness_with(vec![element("Continue", (0, 0, 200, 100), true)], 1);
        assert_eq!(
            harness
                .resolve_target(None, Some("con".to_string()), None, None, None)
                .unwrap(),
            (100, 50)
        );
        assert_eq!(
            harness
                .resolve_target(None, None, Some(12), Some(34), None)
                .unwrap(),
            (12, 34)
        );
    }

    #[test]
    fn result_helpers_emit_status_envelope() {
        let ok: Value = serde_json::from_str(&ok_result(json!({"action": "tap"}))).unwrap();
        assert_eq!(ok["status"], "success");
        let err: Value = serde_json::from_str(&error_result("boom")).unwrap();
        assert_eq!(err["status"], "error");
        assert_eq!(err["message"], "boom");
    }

    #[test]
    fn parse_wakefulness_reads_power_state() {
        assert_eq!(
            parse_wakefulness("mWakefulness=Awake\nmHoldingDisplaySuspendBlocker=true"),
            Some(true)
        );
        assert_eq!(parse_wakefulness("  mWakefulness=Asleep"), Some(false));
        assert_eq!(parse_wakefulness("mWakefulness=Dozing"), Some(false));
        assert_eq!(parse_wakefulness("no power state here"), None);
    }

    #[test]
    fn parse_bool_flag_matches_exact_key_and_value() {
        assert_eq!(
            parse_bool_flag("mAwake=true\nmScreenOnFully=true", "mAwake"),
            Some(true)
        );
        assert_eq!(
            parse_bool_flag("mKeyguardShowing=false", "mKeyguardShowing"),
            Some(false)
        );
        assert_eq!(parse_bool_flag("unrelated", "mKeyguardShowing"), None);
    }

    #[test]
    fn parse_screen_state_blocks_sleep_and_keyguard() {
        let ready = parse_screen_state(
            "mWakefulness=Awake",
            "mAwake=true\nmKeyguardShowing=false\nmCurrentFocus=Window{app}",
        );
        assert_eq!(
            ready,
            ScreenState {
                awake: true,
                locked: false
            }
        );
        assert!(ready.blocked_reason().is_none());

        let asleep = parse_screen_state("mWakefulness=Asleep", "mAwake=false");
        assert_eq!(
            asleep,
            ScreenState {
                awake: false,
                locked: false
            }
        );
        assert!(asleep.blocked_reason().unwrap().contains("asleep"));

        let locked = parse_screen_state("mWakefulness=Awake", "mKeyguardShowing=true");
        assert_eq!(
            locked,
            ScreenState {
                awake: true,
                locked: true
            }
        );
        assert!(locked.blocked_reason().unwrap().contains("locked"));

        let keyguard_window = parse_screen_state(
            "mWakefulness=Awake",
            "mCurrentFocus=Window{com.android.keyguard}",
        );
        assert!(keyguard_window.locked);
        assert!(keyguard_window.blocked_reason().unwrap().contains("locked"));
    }

    #[test]
    fn parse_screen_state_fails_open_without_signal() {
        let state = parse_screen_state("", "");
        assert_eq!(
            state,
            ScreenState {
                awake: true,
                locked: false
            }
        );
        assert!(state.blocked_reason().is_none());
    }

    #[test]
    fn classify_dump_attempt_flags_idle_state_case_insensitively() {
        assert_eq!(
            classify_dump_attempt(Ok("ERROR: Could Not Get Idle State."), "<hierarchy/>"),
            Some(DumpFailure::Idle)
        );
        assert_eq!(
            classify_dump_attempt(Err("error: couldn't get idle state"), ""),
            Some(DumpFailure::Idle)
        );
        assert_eq!(
            classify_dump_attempt(
                Ok("UI hierchary dumped to: /data/local/tmp/oc_dump.xml"),
                "<hierarchy/>"
            ),
            None
        );
    }

    #[test]
    fn cloud_config_requires_both_values() {
        assert_eq!(
            parse_cloud_config(None, None),
            Err(CloudConfigError::Missing(vec![
                CLOUD_URL_ENV,
                CLOUD_KEY_ENV
            ]))
        );
        assert_eq!(
            parse_cloud_config(Some("https://api.example.test"), None),
            Err(CloudConfigError::Missing(vec![CLOUD_KEY_ENV]))
        );
        assert_eq!(
            parse_cloud_config(Some("  "), Some("key")),
            Err(CloudConfigError::Missing(vec![CLOUD_URL_ENV]))
        );
    }

    #[test]
    fn scroll_condition_matches_present_absent_and_package() {
        let condition = ScrollCondition {
            text_present: normalize_terms(Some(vec![" continue ".to_string()])),
            text_absent: normalize_terms(Some(vec!["Error".to_string()])),
            app_package: Some("com.example.app".to_string()),
        };
        assert!(condition.matches("A Continue button", "COM.EXAMPLE.APP"));
        assert!(!condition.matches("a Continue error", "com.example.app"));
        assert!(!condition.matches("nothing here", "com.example.app"));
        assert!(!condition.matches("a Continue button", "com.other.app"));
    }

    #[test]
    fn empty_terms_are_ignored_by_matching() {
        assert!(normalize_terms(Some(vec![String::new(), "  ".to_string()])).is_empty());
        let condition = ScrollCondition {
            text_present: normalize_terms(Some(vec!["go".to_string(), " ".to_string()])),
            ..ScrollCondition::default()
        };
        assert!(condition.matches("GO!", ""));
        assert!(!condition.matches("stop", ""));
    }

    #[test]
    fn scroll_stop_reason_covers_budget_and_timeout() {
        assert_eq!(
            scroll_stop_reason(
                10,
                10,
                Duration::from_millis(10),
                Duration::from_secs(5),
                0,
                None
            ),
            Some("max_scrolls")
        );
        assert_eq!(
            scroll_stop_reason(
                0,
                10,
                Duration::from_secs(6),
                Duration::from_secs(5),
                0,
                None
            ),
            Some("timeout")
        );
        assert_eq!(
            scroll_stop_reason(
                2,
                10,
                Duration::from_millis(1),
                Duration::from_secs(5),
                50,
                Some(50)
            ),
            Some("max_items")
        );
        assert_eq!(
            scroll_stop_reason(
                2,
                10,
                Duration::from_millis(1),
                Duration::from_secs(5),
                0,
                None
            ),
            None
        );
    }

    #[test]
    fn classify_dump_attempt_rejects_empty_or_stale_xml() {
        assert_eq!(
            classify_dump_attempt(Ok("UI hierchary dumped to: file"), ""),
            Some(DumpFailure::EmptyXml)
        );
        assert_eq!(
            classify_dump_attempt(Ok("UI hierchary dumped to: file"), "  \n\t "),
            Some(DumpFailure::EmptyXml)
        );
        assert_eq!(
            classify_dump_attempt(Ok("UI hierchary dumped to: file"), "stale garbage"),
            Some(DumpFailure::EmptyXml)
        );
        assert_eq!(
            classify_dump_attempt(
                Ok("UI hierchary dumped to: file"),
                "<hierarchy rotation=\"0\"><node text=\"OK\"/></hierarchy>"
            ),
            None
        );
    }

    #[test]
    fn classify_dump_attempt_surfaces_non_idle_command_errors() {
        assert_eq!(
            classify_dump_attempt(Err("device offline"), ""),
            Some(DumpFailure::Other)
        );
    }

    #[test]
    fn should_retry_dump_is_bounded_and_category_specific() {
        assert!(should_retry_dump(DumpFailure::Idle, 1));
        assert!(should_retry_dump(DumpFailure::Idle, DUMP_MAX_ATTEMPTS - 1));
        assert!(!should_retry_dump(DumpFailure::Idle, DUMP_MAX_ATTEMPTS));
        assert!(should_retry_dump(DumpFailure::EmptyXml, 1));
        assert!(!should_retry_dump(DumpFailure::EmptyXml, DUMP_MAX_ATTEMPTS));
        assert!(!should_retry_dump(DumpFailure::Other, 1));
    }

    #[test]
    fn dump_error_message_names_reason_path_and_attempts() {
        let msg = dump_error_message(DumpFailure::Idle, 4, "ERROR: could not get idle state.");
        assert!(msg.contains("could not get idle state"));
        assert!(msg.contains("4 attempt"));
        assert!(msg.contains(DUMP_XML_PATH));
        assert!(msg.contains("last output"));

        let msg = dump_error_message(DumpFailure::EmptyXml, 3, "");
        assert!(msg.contains("empty or stale hierarchy XML"));
        assert!(msg.contains("3 attempt"));
        assert!(!msg.contains("last output"));
    }

    #[test]
    fn dump_error_message_truncates_long_output() {
        let long = "x".repeat(DUMP_DETAIL_LIMIT + 100);
        let msg = dump_error_message(DumpFailure::Other, 1, &long);
        assert!(msg.contains('…'));
        assert!(!msg.contains(&"x".repeat(DUMP_DETAIL_LIMIT + 1)));
    }

    #[test]
    fn registry_parsing_accepts_entries_and_defaults_missing_fields() {
        let text = r#"{
            "version": 1,
            "entries": [
                {"serial": "emulator-5554", "label": "usb phone", "endpoint": ""},
                {"serial": "192.168.1.5:5555", "label": "wifi", "endpoint": "192.168.1.5:5557"}
            ],
            "primary": "192.168.1.5:5555",
            "last_pairing": "192.168.1.5:37317",
            "extra": true
        }"#;
        let registry = parse_registry(text);
        assert_eq!(registry.version, 1);
        assert_eq!(registry.entries.len(), 2);
        assert_eq!(registry.entries[0].serial, "emulator-5554");
        assert_eq!(registry.entries[1].endpoint, "192.168.1.5:5557");
        assert_eq!(registry.primary, "192.168.1.5:5555");
        assert_eq!(registry.last_pairing.as_deref(), Some("192.168.1.5:37317"));

        let sparse = parse_registry(r#"{"entries":[{"serial":"abc123"}]}"#);
        assert_eq!(sparse.version, 1);
        assert_eq!(sparse.entries[0].label, "");
        assert_eq!(sparse.entries[0].endpoint, "");
        assert_eq!(sparse.primary, "");
    }

    #[test]
    fn registry_parsing_recovers_from_bad_input_and_normalizes() {
        assert_eq!(parse_registry("not json"), DeviceRegistry::new());
        assert_eq!(parse_registry(""), DeviceRegistry::new());
        let text = r#"{
            "entries": [
                {"serial": "bad serial!", "label": "drop"},
                {"serial": "abc123", "label": "old"},
                {"serial": " abc123 ", "label": "new"},
                {"serial": "ok-456"}
            ],
            "primary": "missing-device"
        }"#;
        let registry = parse_registry(text);
        assert_eq!(registry.entries.len(), 2);
        assert_eq!(registry.entries[0].serial, "abc123");
        assert_eq!(registry.entries[0].label, "new");
        assert_eq!(registry.entries[1].serial, "ok-456");
        assert_eq!(registry.primary, "");
    }

    #[test]
    fn registry_upsert_forget_and_round_trip() {
        let mut registry = DeviceRegistry::new();
        registry.upsert("abc123", "", "usb");
        registry.upsert("192.168.1.5:5555", "192.168.1.5:5557", "wifi");
        assert_eq!(registry.primary, "abc123");
        registry.upsert("abc123", "", "renamed");
        assert_eq!(registry.entries.len(), 2);
        assert_eq!(registry.entries[0].label, "renamed");
        let encoded = serde_json::to_string(&registry).unwrap();
        assert_eq!(parse_registry(&encoded), registry);
        assert!(registry.forget("abc123"));
        assert!(!registry.forget("abc123"));
        assert_eq!(registry.primary, "192.168.1.5:5555");
        assert_eq!(registry.entries.len(), 1);
    }

    #[test]
    fn serial_validation_accepts_usb_and_network_ids() {
        for serial in [
            "emulator-5554",
            "0123456789ABCDEF",
            "abc_123.def",
            "192.168.1.5:5555",
            "localhost:5555",
            "[::1]:5555",
        ] {
            assert!(valid_serial(serial), "rejected valid serial {}", serial);
        }
    }

    #[test]
    fn serial_validation_rejects_injection_and_bad_ports() {
        for serial in [
            "",
            " ",
            "bad serial",
            "host:0",
            "host:65536",
            "host:abc",
            ":5555",
            "host:",
            "a:b:c",
            "foo/bar",
            "'; rm -rf /",
            "[::1]5555",
            &"x".repeat(257),
        ] {
            assert!(!valid_serial(serial), "accepted invalid serial {}", serial);
        }
    }

    #[test]
    fn pair_endpoint_resolves_host_port_without_adb() {
        assert_eq!(
            resolve_pair_endpoint(" 192.168.1.5:37317 ").unwrap(),
            "192.168.1.5:37317"
        );
        assert!(resolve_pair_endpoint("").is_err());
    }

    #[test]
    fn pin_aware_serial_switching_uses_current_value() {
        let harness = harness_with(Vec::new(), 0);
        let initial = serial_pin().unwrap_or_else(|| "test-serial".to_string());
        assert_eq!(harness.current_serial(), initial);
        harness.set_serial("emulator-5554");
        let switched = serial_pin().unwrap_or_else(|| "emulator-5554".to_string());
        assert_eq!(harness.current_serial(), switched);
    }

    #[tokio::test]
    async fn health_rechecks_a_cached_device_and_skips_probes_after_disconnect() {
        use std::io::Write;
        use std::net::TcpListener;

        for state in ["", "offline", "unauthorized"] {
            let mut harness = harness_with(Vec::new(), 0);
            let serial = harness.current_serial();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let client = Arc::new(AdbClient::with_endpoint("127.0.0.1", port));
            Arc::get_mut(&mut harness.inner).unwrap().adb_client = client.clone();
            let online = format!("{serial}\tdevice\n");
            let disconnected = if state.is_empty() {
                String::new()
            } else {
                format!("{serial}\t{state}\n")
            };
            let server = thread::spawn(move || {
                for listing in [online, disconnected] {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = [0; 18];
                    stream.read_exact(&mut request).unwrap();
                    assert_eq!(&request, b"000ehost:devices-l");
                    write!(stream, "OKAY{:04x}{listing}", listing.len()).unwrap();
                }
            });

            client.list_devices_fresh().unwrap();
            let reply: Value = serde_json::from_str(&harness.phone_health_check().await).unwrap();
            server.join().unwrap();
            assert_eq!(reply["status"], "success");
            let health = &reply["result"];
            assert_eq!(health["device_id"], serial);
            assert_eq!(health["is_connected"], false);
            let reason = health["connection_error"].as_str().unwrap();
            assert!(reason.contains("adb devices -l"));
            assert!(reason.contains(if state.is_empty() { "not found" } else { state }));
            assert!(health.get("screen_resolution").is_none());
            assert!(health.get("screen_awake").is_none());
            assert_eq!(health["transport_stats"]["tcp_calls"], 2);
        }
    }

    #[test]
    fn scroll_inputs_are_bounded_and_normalized() {
        assert_eq!(bounded_scrolls(-4), 1);
        assert_eq!(bounded_scrolls(999), MAX_SCROLLS as u32);
        assert_eq!(bounded_items(0), 1);
        assert_eq!(bounded_timeout(-1), Duration::from_millis(1));
        assert_eq!(bounded_timeout(999_999), Duration::from_millis(60_000));
        assert_eq!(bounded_poll(0), Duration::from_millis(1));
        assert_eq!(scroll_direction("DOWN"), "down");
        assert_eq!(scroll_direction("sideways"), "up");
        assert_eq!(
            scroll_distance(Some(" LONG ".to_string())),
            Some("long".to_string())
        );
        assert_eq!(scroll_distance(Some("far".to_string())), None);
    }

    #[test]
    fn labels_from_dom_extracts_visible_text() {
        let dom = "[1] TextView \"Continue\" {0,0,50,20} [clickable]\n\
                   [2] EditText \"\" {0,20,50,60} [editable]\n\
                   [3] Button \"Sign in\" {0,60,50,80} []";
        assert_eq!(labels_from_dom(dom), vec!["Continue", "Sign in"]);
    }

    #[test]
    fn stability_update_tracks_consecutive_equal_observations() {
        assert_eq!(stability_update("same", "other", 3, 2), (0, false));
        assert_eq!(stability_update("same", "same", 0, 2), (1, false));
        assert_eq!(stability_update("same", "same", 1, 2), (2, true));
        assert_eq!(stability_update("same", "same", 0, 1), (1, true));
    }

    #[test]
    fn tesseract_tsv_args_include_image_output_lang_psm_and_config() {
        let args = tesseract_tsv_args("C:/tmp/screen.png", "C:/tmp/screen.ocrout", "eng");
        assert_eq!(
            args,
            vec![
                "C:/tmp/screen.png",
                "C:/tmp/screen.ocrout",
                "-l",
                "eng",
                "--psm",
                "11",
                "tsv"
            ]
        );
    }

    #[test]
    fn ocr_gate_accepts_detected_binary() {
        assert_eq!(
            ocr_gate(Some("tesseract".to_string())).unwrap(),
            "tesseract"
        );
    }

    #[test]
    fn ocr_gate_rejects_missing_binary_with_install_hint() {
        let err = ocr_gate(None).unwrap_err();
        let payload = err.to_json();
        assert_eq!(payload["status"], "error");
        assert_eq!(payload["error"], "unsupported");
        assert_eq!(payload["capability"], "ocr");
        assert_eq!(payload["engine"], "tesseract");
        assert!(
            payload["install_hint"]
                .as_str()
                .unwrap()
                .contains("tesseract")
        );
    }

    #[test]
    fn probe_tesseract_fails_closed_on_missing_binary() {
        assert!(!probe_tesseract("oc-no-such-tesseract-binary-9f3a2b"));
    }

    #[test]
    fn parse_tesseract_tsv_keeps_only_confident_word_boxes() {
        let tsv = concat!(
            "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n",
            "5\t1\t1\t1\t1\t1\t10\t20\t30\t40\t95\tHello\n",
            "5\t1\t1\t1\t1\t2\t50\t20\t20\t40\t15\tweak\n",
            "4\t1\t1\t1\t1\t0\t0\t0\t100\t100\t95\tblock\n",
            "5\t1\t1\t1\t1\t3\t80\t20\t25\t40\t90\tWorld\n",
            "5\t1\t1\t1\t1\t4\t110\t20\t25\t40\tbad\tbroken\n",
            "5\t1\t1\t1\t1\t5\t140\t20\t0\t40\t90\t\n",
        );
        let boxes = parse_tesseract_tsv(tsv, 50);
        assert_eq!(boxes.len(), 2);
        assert_eq!(boxes[0].text, "Hello");
        assert_eq!(
            (boxes[0].left, boxes[0].top, boxes[0].width, boxes[0].height),
            (10, 20, 30, 40)
        );
        assert_eq!(boxes[1].text, "World");
        let as_json = ocr_boxes_to_json(&boxes);
        assert_eq!(as_json[0]["bounds"], json!([10, 20, 40, 60]));
        assert_eq!(as_json[0]["confidence"], 95);
    }

    #[test]
    fn cloud_config_trims_and_validates_scheme() {
        let config =
            parse_cloud_config(Some("  https://api.example.test  "), Some("  secret-key  "))
                .unwrap();
        assert_eq!(config.url, "https://api.example.test");
        assert_eq!(config.key, "secret-key");

        assert!(matches!(
            parse_cloud_config(Some("ftp://api.example.test"), Some("key")),
            Err(CloudConfigError::Invalid(_))
        ));
        let upper = parse_cloud_config(Some("HTTP://api.example.test"), Some("key")).unwrap();
        assert_eq!(upper.url, "HTTP://api.example.test");
    }

    #[test]
    fn cloud_response_maps_not_configured() {
        let response = CloudResponse::not_configured(CloudAction::Status, &[CLOUD_URL_ENV]);
        let value = response.to_value();
        assert_eq!(value["status"], "not_configured");
        assert_eq!(value["configured"], false);
        assert_eq!(value["action"], "status");
        assert_eq!(value["missing"][0], CLOUD_URL_ENV);
        assert!(response.to_json().contains("not_configured"));
    }

    #[test]
    fn cloud_response_maps_invalid_config() {
        let response = CloudResponse::invalid_config(CloudAction::Start, "bad url");
        let value = response.to_value();
        assert_eq!(value["status"], "invalid_config");
        assert_eq!(value["configured"], false);
        assert!(value["message"].as_str().unwrap().contains("bad url"));
    }

    #[test]
    fn cloud_call_never_fabricates_success() {
        let config = parse_cloud_config(Some("https://api.example.test"), Some("key")).unwrap();
        for action in [CloudAction::Status, CloudAction::Start, CloudAction::Stop] {
            let response = cloud_call(action, &config);
            assert_eq!(response.status, "unavailable");
            assert!(response.configured);
            let value: Value =
                serde_json::from_str(&response.to_json()).expect("valid cloud response JSON");
            assert_eq!(value["status"], "unavailable");
            assert_ne!(value["status"], "success");
        }
    }

    #[test]
    fn parse_config_reads_known_keys() {
        let config = parse_config(
            r#"{"platform":"android","adb":"D:\\platform-tools\\adb.exe","serial":"abc123"}"#,
        );
        assert_eq!(config.platform, "android");
        assert_eq!(config.adb, r"D:\platform-tools\adb.exe");
        assert_eq!(config.serial, "abc123");
    }

    #[test]
    fn parse_config_defaults_on_partial_and_invalid_input() {
        let partial = parse_config(r#"{"platform":"android"}"#);
        assert_eq!(partial.platform, "android");
        assert!(partial.adb.is_empty());
        assert!(partial.serial.is_empty());

        let empty = parse_config("{}");
        assert!(empty.platform.is_empty());
        assert!(empty.adb.is_empty());
        assert!(empty.serial.is_empty());

        let invalid = parse_config("not json at all");
        assert!(invalid.platform.is_empty());
        assert!(invalid.adb.is_empty());
        assert!(invalid.serial.is_empty());
    }

    #[test]
    fn config_key_validation_accepts_only_allowlist() {
        assert!(valid_config_key("platform"));
        assert!(valid_config_key("adb"));
        assert!(valid_config_key("serial"));
        assert!(!valid_config_key("PLATFORM"));
        assert!(!valid_config_key("unknown"));
        assert!(!valid_config_key(""));
    }

    #[test]
    fn set_config_value_updates_only_target_key() {
        let mut config = PhoneConfig::default();
        set_config_value(&mut config, "platform", "android");
        set_config_value(&mut config, "adb", "/usr/bin/adb");
        set_config_value(&mut config, "serial", "emulator-5554");
        assert_eq!(config.platform, "android");
        assert_eq!(config.adb, "/usr/bin/adb");
        assert_eq!(config.serial, "emulator-5554");

        // Unknown keys are a no-op; callers must validate first.
        set_config_value(&mut config, "bogus", "x");
        assert_eq!(config.platform, "android");
        assert_eq!(config.adb, "/usr/bin/adb");
        assert_eq!(config.serial, "emulator-5554");
    }

    #[test]
    fn config_serializes_known_keys() {
        let config = PhoneConfig {
            platform: "android".to_string(),
            adb: "adb".to_string(),
            serial: "s".to_string(),
        };
        let value: Value = serde_json::to_value(&config).unwrap();
        assert_eq!(value["platform"], "android");
        assert_eq!(value["adb"], "adb");
        assert_eq!(value["serial"], "s");
    }

    #[test]
    fn version_constant_matches_package_version() {
        assert_eq!(PHONE_HARNESS_VERSION, env!("CARGO_PKG_VERSION"));
        assert!(!PHONE_HARNESS_VERSION.is_empty());
    }

    #[test]
    fn watch_source_requires_exactly_one_source_and_http_url() {
        assert_eq!(
            validate_watch_source(Some("https://example.test/v.mp4"), Some("/sdcard/v.mp4"))
                .unwrap_err(),
            "provide exactly one of url or path"
        );
        assert_eq!(
            validate_watch_source(None, None).unwrap_err(),
            "one of url or path is required"
        );
        assert!(validate_watch_source(Some("ftp://example.test/v.mp4"), None).is_err());
        assert!(validate_watch_source(Some("plain text"), None).is_err());
        assert_eq!(
            validate_watch_source(Some("  http://example.test/v.mp4  "), None).unwrap(),
            WatchSource::Url("http://example.test/v.mp4".to_string())
        );
        assert_eq!(
            validate_watch_source(None, Some(" /sdcard/videos/clip.mp4 ")).unwrap(),
            WatchSource::Path("/sdcard/videos/clip.mp4".to_string())
        );
        assert!(validate_watch_source(None, Some("https://example.test/v.mp4")).is_err());
    }

    #[test]
    fn watch_numeric_and_text_params_are_bounded() {
        assert_eq!(validate_watch_fps(1).unwrap(), 1);
        assert_eq!(validate_watch_fps(4).unwrap(), 4);
        assert!(validate_watch_fps(0).is_err());
        assert!(validate_watch_fps(5).is_err());
        assert_eq!(validate_watch_seconds(30).unwrap(), 30);
        assert!(validate_watch_seconds(0).is_err());
        assert!(validate_watch_seconds(121).is_err());
        assert_eq!(validate_watch_timeout(300).unwrap(), 300);
        assert!(validate_watch_timeout(0).is_err());
        assert!(validate_watch_timeout(3601).is_err());
        assert_eq!(validate_watch_detail(" BALANCED ").unwrap(), "balanced");
        assert_eq!(validate_watch_detail("transcript").unwrap(), "transcript");
        assert!(validate_watch_detail("cloud").is_err());
        assert_eq!(
            validate_watch_question("  What happens next?  ").unwrap(),
            "  What happens next?  "
        );
        assert!(validate_watch_question("   ").is_err());
    }

    #[test]
    fn watch_open_command_uses_view_intent_and_video_mime_for_local_files() {
        let url = WatchSource::Url("https://example.test/v.mp4".to_string());
        let path = WatchSource::Path("/sdcard/DCIM/clip.mp4".to_string());
        let url_cmd = watch_open_command(&url);
        assert!(url_cmd.contains("-a android.intent.action.VIEW"));
        assert!(url_cmd.contains("-d 'https://example.test/v.mp4'"));
        assert!(!url_cmd.contains("-t video/*"));
        let path_cmd = watch_open_command(&path);
        assert!(path_cmd.contains("-t video/*"));
        assert!(path_cmd.contains("-d '/sdcard/DCIM/clip.mp4'"));
    }

    #[test]
    fn watch_ffmpeg_args_match_the_existing_recorder_pipeline() {
        assert_eq!(
            watch_ffmpeg_args("C:/tmp/oc_screen", 2.0, "C:/tmp/watch.mp4"),
            vec![
                "-y",
                "-framerate",
                "2",
                "-i",
                "C:/tmp/oc_screen/frame_%05d.png",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "C:/tmp/watch.mp4",
            ]
        );
    }

    #[test]
    fn watch_args_force_local_engine_and_verbatim_question() {
        let args = watch_args(
            "C:/skills/watch/watch.py",
            "C:/tmp/capture.mp4",
            "efficient",
            "What is on the card?",
            "C:/tmp/oc_watch_report",
        );
        assert_eq!(
            args,
            vec![
                "C:/skills/watch/watch.py",
                "C:/tmp/capture.mp4",
                "--engine",
                "local",
                "--detail",
                "efficient",
                "--question",
                "What is on the card?",
                "--out-dir",
                "C:/tmp/oc_watch_report",
            ]
        );
        assert!(args.iter().any(|arg| arg == "local"));
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_ascii_lowercase().contains("gemini"))
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_ascii_lowercase().contains("cloud"))
        );
    }

    #[test]
    fn watch_video_path_defaults_to_a_temporary_mp4() {
        let generated = watch_video_path(None, "watch-7-12345");
        assert!(generated.ends_with("oc_watch_watch-7-12345.mp4"));
        assert_eq!(
            watch_video_path(Some(" C:/out/watch.mp4 "), "watch-7-12345"),
            "C:/out/watch.mp4"
        );
    }

    #[test]
    fn watch_secure_window_error_is_explicit_and_preserves_session() {
        let text = watch_error_detail(
            "secure_window",
            Some("watch-1-42"),
            "screencap returned no pixels; no analysis was attempted",
        );
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "error");
        assert_eq!(value["message"], "secure_window");
        assert_eq!(value["session_id"], "watch-1-42");
        assert!(
            value["detail"]
                .as_str()
                .unwrap()
                .contains("no analysis was attempted")
        );
        let plain: Value = serde_json::from_str(&watch_error("no_frames_captured", None)).unwrap();
        assert_eq!(plain["message"], "no_frames_captured");
        assert!(plain.get("session_id").is_none());
    }

    #[test]
    fn parse_watch_report_extracts_real_frames_cues_and_answer() {
        let fixture = concat!(
            "# Watch report\n",
            "## Frames\n",
            "- /tmp/watch/frame_00000.png @ 00:00.500\n",
            "| /tmp/watch/frame_00001.png | 00:01.250 |\n",
            "not a frame line\n",
            "\n",
            "## Transcript\n",
            "[00:00.500] hello world\n",
            "00:01.250 --> 00:02.500 second line\n",
            "\n",
            "## Answer\n",
            "The cat sits on the mat.\n",
        );
        let report = parse_watch_report(fixture);
        assert_eq!(
            report.frames,
            vec![
                WatchFrame {
                    path: "/tmp/watch/frame_00000.png".to_string(),
                    timestamp: "00:00.500".to_string(),
                },
                WatchFrame {
                    path: "/tmp/watch/frame_00001.png".to_string(),
                    timestamp: "00:01.250".to_string(),
                },
            ]
        );
        assert_eq!(
            report.transcript_cues,
            vec![
                TranscriptCue {
                    timestamp: "00:00.500".to_string(),
                    text: "hello world".to_string(),
                },
                TranscriptCue {
                    timestamp: "00:01.250".to_string(),
                    text: "second line".to_string(),
                },
            ]
        );
        assert!(report.transcript_present);
        assert_eq!(report.answer, "The cat sits on the mat.");
    }

    #[test]
    fn parse_watch_report_reads_watch_style_frame_lines_and_placeholder_transcript() {
        let fixture = concat!(
            "# watch: video report\n",
            "## Frames\n",
            "Frames live at: `C:/tmp/watch-abc/frames`\n",
            "- `C:/tmp/watch-abc/frames/frame_0001.jpg` (t=00:00, reason=uniform)\n",
            "\n",
            "## Transcript\n",
            "_Fallback disabled; no captions available._\n",
        );
        let report = parse_watch_report(fixture);
        assert_eq!(
            report.frames,
            vec![WatchFrame {
                path: "C:/tmp/watch-abc/frames/frame_0001.jpg".to_string(),
                timestamp: "00:00".to_string(),
            }]
        );
        assert!(!report.transcript_present);
        assert!(report.transcript_cues.is_empty());
        assert!(report.answer.is_empty());
    }

    #[test]
    fn parse_watch_report_does_not_invent_transcript_or_answer() {
        let fixture = "## Frames\n- /tmp/watch/frame_00000.png @ 1.5s\n";
        let report = parse_watch_report(fixture);
        assert!(!report.transcript_present);
        assert!(report.transcript_cues.is_empty());
        assert!(report.answer.is_empty());
        assert_eq!(report.frames[0].timestamp, "1.5s");
        let inline = parse_watch_report("Answer: short answer\n");
        assert_eq!(inline.answer, "short answer");
        assert!(!inline.transcript_present);
    }

    #[test]
    fn find_watch_report_prefers_a_report_file() {
        let dir = std::env::temp_dir().join(format!("oc_watch_test_{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "notes").unwrap();
        std::fs::write(dir.join("watch_report.md"), "## Answer\nreal").unwrap();
        let found = find_watch_report(&dir.to_string_lossy()).unwrap();
        assert_eq!(
            found.file_name().unwrap().to_string_lossy(),
            "watch_report.md"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn run_bounded_command_drains_chatty_stdout() {
        // Enough output to fill the OS pipe buffer if the parent does not read.
        let mut cmd = Command::new("cmd");
        cmd.args([
            "/C",
            "for /L %i in (1,1,4000) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        ]);
        let out = run_bounded_command(cmd, Duration::from_secs(20)).unwrap();
        assert!(out.status.success());
        assert!(out.stdout.len() > 64_000);
    }

    // --- screen security classifier -------------------------------------

    /// Real API 30 window dump shape: symbolic flags on their own wrapped line.
    const SECURE_WINDOW_DUMP: &str = "\
  Window #6 Window{abe1f6c u0 com.bench.securefixture/com.bench.securefixture.SecureActivity}:
    mDisplayId=0 rootTaskId=29 mSession=Session{41e6e79 29743:u0a10155} mClient=android.os.BinderProxy@d5e301f
    mOwnerUid=10155 showForAllUsers=false package=com.bench.securefixture appop=NONE
    mAttrs={(0,0)(fillxfill) sim={adjust=pan forwardNavigation} ty=BASE_APPLICATION wanim=0x10302fe
      fl=KEEP_SCREEN_ON LAYOUT_IN_SCREEN SECURE LAYOUT_INSET_DECOR SPLIT_TOUCH HARDWARE_ACCELERATED DRAWS_SYSTEM_BAR_BACKGROUNDS
      pfl=FORCE_DRAW_STATUS_BAR_BACKGROUND FIT_INSETS_CONTROLLED
      fitSides=}
  Window #7 Window{f7d1d78 u0 com.bench.mira/com.bench.mira.MainActivity}:
    mOwnerUid=10154 showForAllUsers=false package=com.bench.mira appop=NONE
    mAttrs={(0,0)(fillxfill) sim={adjust=resize forwardNavigation} ty=BASE_APPLICATION wanim=0x10302fe
      fl=KEEP_SCREEN_ON LAYOUT_IN_SCREEN LAYOUT_INSET_DECOR SPLIT_TOUCH HARDWARE_ACCELERATED DRAWS_SYSTEM_BAR_BACKGROUNDS
      pfl=FORCE_DRAW_STATUS_BAR_BACKGROUND FIT_INSETS_CONTROLLED
      fitSides=}
  Window #8 Window{2222222 u0 com.example.noflag/com.example.noflag.Blank}:
    mOwnerUid=10300 package=com.example.noflag appop=NONE
    mAttrs={(0,0)(fillxfill) ty=BASE_APPLICATION
      pfl=FORCE_DRAW_STATUS_BAR_BACKGROUND
      fitSides=}
";

    const SECURE_ACTIVITY_DUMP: &str = "\
DISPLAYS (dumpsys activity activities)
    mResumedActivity: ActivityRecord{4ef83ad u0 com.bench.mira/.MainActivity t19}
  topResumedActivity=ActivityRecord{df6fee3 u0 com.bench.securefixture/.SecureActivity t29}
  mCurrentFocus=Window{abe1f6c u0 com.bench.securefixture/com.bench.securefixture.SecureActivity}
";

    /// Real SurfaceFlinger shape. The display composition block also reports
    /// `isSecure=true` on a normal screen; only the per-layer line counts.
    const SECURE_FLINGER_DUMP: &str = "\
* Layer 0x7f30f6379420 (com.bench.securefixture/com.bench.securefixture.SecureActivity#0)
      isSecure=true geomUsesSourceCrop=true geomBufferUsesDisplayInverseTransform=false
     1.0000  0.0000  0.0000
      type=1 appId=10155 composition type=DEVICE (2)
* Layer 0x7f30e63b4210 (Task=29#0)
      isSecure=false geomUsesSourceCrop=false geomBufferUsesDisplayInverseTransform=false
Displays (1 entries)
+ DisplayDevice{8141241408256768, internal, primary, \"EMU_display_0\"}
   isVirtual=false hwcId=8141241408256768
   isEnabled=true isSecure=true usesClientComposition=false usesDeviceComposition=true
";

    const SECURE_LAYER_LIST: &str = "\
com.bench.securefixture/com.bench.securefixture.SecureActivity#0
com.bench.mira/com.bench.mira.MainActivity#0
";

    fn foreground_of(text: &str) -> Foreground {
        parse_foreground_activity(text).expect("fixture has a resumed activity")
    }

    #[test]
    fn security_flag_parsing_accepts_hex_and_symbolic_values() {
        assert_eq!(parse_hex_flags("0x00002000"), Some(FLAG_SECURE_BIT));
        assert_eq!(parse_hex_flags("#81810100"), Some(0x8181_0100));
        assert_eq!(parse_hex_flags("81810100"), Some(0x8181_0100));
        assert_eq!(parse_hex_flags("SECURE"), None);
        assert_eq!(parse_hex_flags("0xZZZZ"), None);

        assert_eq!(flag_secure("0x00002000"), Some(true));
        assert_eq!(flag_secure("0x00000000"), Some(false));
        assert_eq!(flag_secure("#81810100"), Some(false));
        assert_eq!(flag_secure("SECURE"), Some(true));
        assert_eq!(flag_secure("FULLSCREEN|SECURE"), Some(true));
        assert_eq!(flag_secure("fullscreen|flag_secure"), Some(true));
        assert_eq!(
            flag_secure(
                "KEEP_SCREEN_ON LAYOUT_IN_SCREEN SECURE LAYOUT_INSET_DECOR SPLIT_TOUCH HARDWARE_ACCELERATED DRAWS_SYSTEM_BAR_BACKGROUNDS"
            ),
            Some(true)
        );
        assert_eq!(
            flag_secure("KEEP_SCREEN_ON LAYOUT_IN_SCREEN LAYOUT_INSET_DECOR SPLIT_TOUCH"),
            Some(false)
        );
        // A missing or malformed value is unknown, never false.
        assert_eq!(flag_secure(""), None);
        assert_eq!(flag_secure("   "), None);
        assert_eq!(flag_secure("0x"), None);
    }

    #[test]
    fn security_flag_value_keeps_symbolic_lists_and_ignores_private_flags() {
        let secure_line = "      fl=KEEP_SCREEN_ON LAYOUT_IN_SCREEN SECURE LAYOUT_INSET_DECOR";
        assert_eq!(
            flag_value(secure_line).as_deref(),
            Some("KEEP_SCREEN_ON LAYOUT_IN_SCREEN SECURE LAYOUT_INSET_DECOR")
        );
        let hex_line = "    mAttrs=WM.LayoutParams{(0,0) ty=1 fl=0x00002000 pfl=0x8 fmt=-3}";
        assert_eq!(flag_value(hex_line).as_deref(), Some("0x00002000"));
        assert_eq!(flag_value("      pfl=0x8"), None);
        // Trailing brace from a single-line symbolic list must not leak.
        assert_eq!(
            flag_value("      fl=NOT_FOCUSABLE LAYOUT_no_LIMITS LAYOUT_INSET_DECOR}").as_deref(),
            Some("NOT_FOCUSABLE LAYOUT_no_LIMITS LAYOUT_INSET_DECOR")
        );
    }

    #[test]
    fn security_foreground_prefers_top_resumed_and_qualifies_components() {
        let foreground = foreground_of(SECURE_ACTIVITY_DUMP);
        assert_eq!(foreground.package, "com.bench.securefixture");
        assert_eq!(
            foreground.activity,
            "com.bench.securefixture.SecureActivity"
        );
        assert_eq!(
            foreground.component,
            "com.bench.securefixture/com.bench.securefixture.SecureActivity"
        );
        assert_eq!(foreground.source, "topResumedActivity");

        let shorthand = foreground_of("  ResumedActivity: ActivityRecord{1 u0 com.x/.Main t1}\n");
        assert_eq!(shorthand.activity, "com.x.Main");
        assert_eq!(shorthand.component, "com.x/com.x.Main");
        assert!(parse_foreground_activity("nothing here").is_none());
    }

    #[test]
    fn security_window_correlation_matches_activity_then_package() {
        let windows = parse_windows(SECURE_WINDOW_DUMP);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].secure, Some(true));
        assert_eq!(windows[1].secure, Some(false));
        assert_eq!(windows[2].secure, None);
        assert_eq!(
            window_secure_state(Some(&foreground_of(SECURE_ACTIVITY_DUMP)), &windows),
            TriState::True
        );
        let mira = foreground_of(
            "  topResumedActivity=ActivityRecord{1 u0 com.bench.mira/.MainActivity t1}\n",
        );
        assert_eq!(window_secure_state(Some(&mira), &windows), TriState::False);

        let other = foreground_of(
            "  topResumedActivity=ActivityRecord{1 u0 com.example.noflag/.OtherActivity t1}\n",
        );
        // Same package, different activity, window has no flag line: unknown.
        assert_eq!(other.activity, "com.example.noflag.OtherActivity");
        assert_eq!(
            window_secure_state(Some(&other), &windows),
            TriState::Unknown
        );
    }

    #[test]
    fn security_missing_metadata_is_unknown_never_false() {
        let windows = parse_windows(SECURE_WINDOW_DUMP);
        assert_eq!(window_secure_state(None, &windows), TriState::Unknown);
        assert_eq!(
            window_secure_state(Some(&foreground_of(SECURE_ACTIVITY_DUMP)), &[]),
            TriState::Unknown
        );
        let unknown_package =
            foreground_of("  topResumedActivity=ActivityRecord{1 u0 com.absent/.Main t1}\n");
        assert_eq!(
            window_secure_state(Some(&unknown_package), &windows),
            TriState::Unknown
        );
    }

    #[test]
    fn surface_protection_reads_per_layer_issecure_only() {
        let secure = surface_protection(
            SECURE_LAYER_LIST,
            SECURE_FLINGER_DUMP,
            "com.bench.securefixture",
            "com.bench.securefixture.SecureActivity",
        );
        assert_eq!(secure.protected, Some(true));
        assert!(
            secure
                .snippets
                .iter()
                .any(|line| line.contains("isSecure=true"))
        );

        // Same dump, normal package: the display block's isSecure=true must not
        // be read as layer evidence.
        let normal = surface_protection(
            SECURE_LAYER_LIST,
            SECURE_FLINGER_DUMP,
            "com.bench.mira",
            "com.bench.mira.MainActivity",
        );
        assert_eq!(normal.protected, None);
        assert!(normal.snippets.is_empty());

        let absent = surface_protection(
            SECURE_LAYER_LIST,
            SECURE_FLINGER_DUMP,
            "com.absent",
            "com.absent.Main",
        );
        assert_eq!(absent.protected, None);
        assert!(absent.layers.is_empty());

        let layer_marker = surface_protection(
            "",
            "* Layer 0x1 (com.bench.mira/com.bench.mira.MainActivity#0)\n      isSecure=false\n",
            "com.bench.mira",
            "com.bench.mira.MainActivity",
        );
        assert_eq!(layer_marker.protected, Some(false));
    }

    #[test]
    fn surface_protection_does_not_borrow_a_sibling_activity_layer() {
        // Both activities share a package; a lingering secure layer must not
        // answer for the normal activity that is actually in front.
        let dump = "\
* Layer 0x1 (com.bench.securefixture/com.bench.securefixture.SecureActivity#0)
      isSecure=true geomUsesSourceCrop=true
Displays (1 entries)
   isEnabled=true isSecure=true usesClientComposition=false
* Layer 0x2 (com.bench.securefixture/com.bench.securefixture.NormalActivity#0)
      isSecure=false geomUsesSourceCrop=true
";
        let normal = surface_protection(
            "",
            dump,
            "com.bench.securefixture",
            "com.bench.securefixture.NormalActivity",
        );
        assert_eq!(normal.protected, Some(false));
        let secure = surface_protection(
            "",
            dump,
            "com.bench.securefixture",
            "com.bench.securefixture.SecureActivity",
        );
        assert_eq!(secure.protected, Some(true));
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 12);
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        // The metrics decoder measures pixels; it does not verify chunk CRCs.
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    fn test_png(width: u32, height: u32, pixels: &[(u8, u8, u8)]) -> Vec<u8> {
        let mut raw = Vec::new();
        for row in 0..height as usize {
            raw.push(0u8);
            for col in 0..width as usize {
                let (red, green, blue) = pixels[row * width as usize + col];
                raw.extend_from_slice(&[red, green, blue]);
            }
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = Vec::new();
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        png.extend(png_chunk(b"IHDR", &header));
        png.extend(png_chunk(
            b"IDAT",
            &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
        ));
        png.extend(png_chunk(b"IEND", &[]));
        png
    }

    #[test]
    fn pixel_stats_measure_black_ratio_and_luminance() {
        let black = png_stats(&test_png(2, 2, &[(0, 0, 0); 4])).unwrap();
        assert_eq!((black.width, black.height), (2, 2));
        assert!((black.black_ratio - 1.0).abs() < 1e-9);
        assert!(black.mean_luminance.abs() < 1e-9);
        assert_eq!(black.unique_colors, 1);
        assert!(!black.unique_colors_capped);

        let mixed = png_stats(&test_png(
            2,
            2,
            &[(0, 0, 0), (0, 0, 0), (255, 255, 255), (0, 0, 0)],
        ))
        .unwrap();
        assert!((mixed.black_ratio - 0.75).abs() < 1e-9);
        assert_eq!(mixed.unique_colors, 2);
        assert!((mixed.mean_luminance - 63.75).abs() < 1e-6);
        assert!(mixed.luminance_stddev > 0.0);

        // RGB <= 8 counts as black, 9 does not.
        let edge = png_stats(&test_png(2, 1, &[(8, 8, 8), (9, 9, 9)])).unwrap();
        assert!((edge.black_ratio - 0.5).abs() < 1e-9);
    }

    #[test]
    fn png_decoder_rejects_bad_input() {
        assert!(decode_png(b"not a png at all, definitely not").is_err());
        assert!(decode_png(b"").is_err());
        let truncated = &test_png(1, 1, &[(1, 2, 3)])[..24];
        assert!(decode_png(truncated).is_err());
    }

    #[test]
    fn frames_change_detects_different_content() {
        let a = png_stats(&test_png(4, 4, &[(0, 0, 0); 16])).unwrap();
        let b = png_stats(&test_png(4, 4, &[(255, 255, 255); 16])).unwrap();
        assert_eq!(a.fingerprint, a.fingerprint);
        assert!(fingerprints_change(&[a.fingerprint, b.fingerprint]));
        assert!(!fingerprints_change(&[a.fingerprint, a.fingerprint]));
        assert!(!fingerprints_change(&[]));
    }

    #[test]
    fn tri_state_and_classification_serialize_as_documented_strings() {
        assert_eq!(json!(TriState::True), json!("true"));
        assert_eq!(json!(TriState::False), json!("false"));
        assert_eq!(json!(TriState::Unknown), json!("unknown"));
        assert_eq!(
            json!(SecurityClass::SecureConfirmed),
            json!("SECURE_CONFIRMED")
        );
        assert_eq!(
            json!(SecurityClass::BlackContentLikely),
            json!("BLACK_CONTENT_LIKELY")
        );
        assert_eq!(
            json!(SecurityClass::SourceInaccessible),
            json!("SOURCE_INACCESSIBLE")
        );
    }

    fn security_input(
        window_secure: TriState,
        surface_protected: TriState,
        source_invalid: bool,
        frames_black: bool,
        frames_change: bool,
        controls_visible: bool,
    ) -> SecurityInput {
        SecurityInput {
            window_secure,
            surface_protected,
            source_invalid,
            frames_black,
            frames_change,
            controls_visible,
        }
    }

    #[test]
    fn classification_covers_every_state_and_its_precedence() {
        let classify = |input: &SecurityInput| classify_security(input).0;
        // Direct window evidence wins over black pixels and a bad source.
        assert_eq!(
            classify(&security_input(
                TriState::True,
                TriState::Unknown,
                false,
                false,
                false,
                false
            )),
            SecurityClass::SecureConfirmed
        );
        assert_eq!(
            classify(&security_input(
                TriState::True,
                TriState::True,
                true,
                false,
                false,
                false
            )),
            SecurityClass::SecureConfirmed
        );
        // Protected layer evidence wins over an inaccessible source.
        assert_eq!(
            classify(&security_input(
                TriState::Unknown,
                TriState::True,
                true,
                false,
                false,
                false
            )),
            SecurityClass::ProtectedContentIndicated
        );
        // No pixels and no conclusive metadata.
        assert_eq!(
            classify(&security_input(
                TriState::False,
                TriState::Unknown,
                true,
                false,
                false,
                false
            )),
            SecurityClass::SourceInaccessible
        );
        // Black frame with a not-secure window and changing content.
        assert_eq!(
            classify(&security_input(
                TriState::False,
                TriState::Unknown,
                false,
                true,
                true,
                false
            )),
            SecurityClass::BlackContentLikely
        );
        // … or visible controls.
        assert_eq!(
            classify(&security_input(
                TriState::False,
                TriState::Unknown,
                false,
                true,
                false,
                true
            )),
            SecurityClass::BlackContentLikely
        );
        // A black PNG alone is never "secure" and never "content".
        assert_eq!(
            classify(&security_input(
                TriState::Unknown,
                TriState::Unknown,
                false,
                true,
                true,
                true
            )),
            SecurityClass::BlackUnclassified
        );
        assert_eq!(
            classify(&security_input(
                TriState::False,
                TriState::Unknown,
                false,
                true,
                false,
                false
            )),
            SecurityClass::BlackUnclassified
        );
        // Non-black pixels.
        assert_eq!(
            classify(&security_input(
                TriState::False,
                TriState::Unknown,
                false,
                false,
                false,
                false
            )),
            SecurityClass::ContentVisible
        );
        assert_eq!(
            classify(&security_input(
                TriState::Unknown,
                TriState::Unknown,
                false,
                false,
                false,
                false
            )),
            SecurityClass::ContentVisible
        );
    }

    #[test]
    fn zero_byte_capture_with_secure_window_reports_secure_confirmed() {
        // The emulator returns 0 bytes for a FLAG_SECURE window; the metadata
        // must still produce SECURE_CONFIRMED instead of a capture failure.
        let report = SecurityReport {
            classification: SecurityClass::SecureConfirmed,
            window_secure: TriState::True,
            reason: "the target window sets FLAG_SECURE (0x00002000)".to_string(),
            errors: vec!["screencap produced 0 bytes".to_string()],
            ..SecurityReport::default()
        };
        let value = report.to_json();
        assert_eq!(value["classification"], json!("SECURE_CONFIRMED"));
        assert_eq!(value["window_secure"], json!("true"));
        assert_eq!(value["frames_analyzed"], json!(0));
        assert_eq!(value["secure_flag_bit"], json!("0x00002000"));
        assert!(value["pixel_stats"].as_array().is_some_and(Vec::is_empty));

        let secure = SecurityReport {
            classification: classify_security(&security_input(
                TriState::True,
                TriState::Unknown,
                true,
                false,
                false,
                false,
            ))
            .0,
            ..SecurityReport::default()
        };
        assert_eq!(secure.classification, SecurityClass::SecureConfirmed);
    }

    #[test]
    fn security_frame_paths_reads_a_directory_and_respects_the_limit() {
        let dir = std::env::temp_dir().join(format!("oc_security_test_{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("frame_00002.png"), b"x").unwrap();
        std::fs::write(dir.join("frame_00000.png"), b"x").unwrap();
        std::fs::write(dir.join("frame_00001.png"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        let paths =
            security_frame_paths(None, Some(&dir.to_string_lossy()), 2).expect("dir listing works");
        assert_eq!(paths.len(), 2);
        assert!(paths[0].ends_with("frame_00000.png"));
        assert!(paths[1].ends_with("frame_00001.png"));

        let explicit = security_frame_paths(
            Some(&[
                "  a.png  ".to_string(),
                "b.png".to_string(),
                "c.png".to_string(),
            ]),
            None,
            2,
        )
        .unwrap();
        assert_eq!(explicit, vec!["a.png".to_string(), "b.png".to_string()]);

        assert!(security_frame_paths(None, Some("Z:/definitely/missing"), 3).is_err());
        assert!(security_frame_paths(None, None, 3).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn security_frames_and_limits_are_bounded() {
        assert_eq!(default_security_frames(), 3);
        assert_eq!(bounded_security_frames(0), 1);
        assert_eq!(bounded_security_frames(-5), 1);
        assert_eq!(bounded_security_frames(3), 3);
        assert_eq!(bounded_security_frames(99), SECURITY_MAX_FRAMES as usize);
    }

    #[test]
    fn zero_frame_watch_error_names_secure_window_with_evidence() {
        let security = SecurityReport {
            classification: SecurityClass::SecureConfirmed,
            window_secure: TriState::True,
            ..SecurityReport::default()
        }
        .to_json();
        let error = watch_error_security(
            "secure_window",
            "watch-1-2",
            "screencap returned no pixels and the target window sets FLAG_SECURE",
            security,
        );
        let value: Value = serde_json::from_str(&error).unwrap();
        assert_eq!(value["status"], json!("error"));
        assert_eq!(value["message"], json!("secure_window"));
        assert_eq!(value["session_id"], json!("watch-1-2"));
        assert_eq!(
            value["security"]["classification"],
            json!("SECURE_CONFIRMED")
        );
        // The generic capture failure must not be reported when the window
        // metadata already proves the refusal.
        assert_ne!(value["message"], json!("no_frames_captured"));
    }

    // --- v1.0.0 unit & mock-TCP engine tests ----------------------------

    #[test]
    fn v1_xml_view_hierarchy_diff_and_find_elements() {
        let vh = concat!(
            "TASK 12 id=42 userId=0\n",
            "  ACTIVITY com.example.shop/.MainActivity 1a2b3c pid=100\n",
            "    View Hierarchy:\n",
            "      DecorView@111[MainActivity]\n",
            "        android.widget.LinearLayout{222 V.E...... ........ 0,100-1080,2300 #7f01 app:id/root}\n",
            "          android.widget.Button{333 VFED..C.. ........ 20,40-320,140 #7f02 app:id/pay_btn} text=\"Pay Now\"\n",
            "          android.widget.EditText{444 VFED..C.. ........ 20,200-900,320 #7f03 app:id/note_input}\n",
            "          android.widget.TextView{555 G.E...... ........ 0,0-100,50 #7f04 app:id/hidden}\n",
        );
        let (pkg, nodes) = parse_view_hierarchy(vh);
        assert_eq!(pkg, "com.example.shop");
        assert!(
            nodes
                .iter()
                .any(|n| n.short_id() == "pay_btn" && n.bounds == (20, 140, 320, 240))
        );
        assert!(!nodes.iter().any(|n| n.short_id() == "hidden"));
        let matches = find_elements(
            &nodes,
            &ElementQuery {
                resource_id: Some("pay_btn"),
                clickable: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["center"], json!([170, 190]));
        let fp1 = dom_fingerprint(&nodes);
        let mut nodes2 = nodes.clone();
        nodes2.pop();
        let diff = diff_dom(&nodes, &nodes2, false);
        assert_eq!(diff["unchanged"], json!(false));
        assert_eq!(diff["removed_count"], json!(1));
        assert_ne!(fp1, dom_fingerprint(&nodes2));
    }

    #[test]
    fn v1_pure_rust_png_crop_resize_som_and_diff() {
        let raw = test_png(40, 20, &[(20, 40, 80); 800]);
        let els = vec![element("OK", (2, 2, 18, 16), true)];
        let (som_png, w, h, drawn) =
            image::process_screenshot_png(&raw, Some(&els), None, Some(20)).unwrap();
        assert_eq!((w, h), (20, 10));
        assert_eq!(drawn, 1);
        assert!(som_png.starts_with(b"\x89PNG"));
        let decoded = image::decode_png_rgba(&som_png).unwrap();
        assert_eq!((decoded.width, decoded.height), (20, 10));
        let (same_mean, _) = image::frame_diff_score(&decoded, &decoded);
        assert!(same_mean.abs() < 1e-9);
        let white = image::decode_png_rgba(&test_png(20, 10, &[(255, 255, 255); 200])).unwrap();
        let (diff_mean, changed_ratio) = image::frame_diff_score(&decoded, &white);
        assert!(diff_mean > 0.5);
        assert!(changed_ratio > 0.9);
    }

    #[test]
    fn v1_parsers_notifications_content_device_app_media_and_keys() {
        assert_eq!(key_code("KEYCODE_CTRL_LEFT"), Some(113));
        assert_eq!(key_code("187"), Some(187));
        assert_eq!(
            parsers::parse_window_policy_state(
                "  interactiveState=INTERACTIVE_STATE_AWAKE\n  mIsShowing=false\n"
            ),
            Some((true, false))
        );
        assert_eq!(
            parsers::parse_window_policy_state(
                "  screenState=SCREEN_STATE_ON\n  mShowingLockscreen=true\n"
            ),
            Some((true, true))
        );
        let notif_dump = concat!(
            "  NotificationRecord(0x1 pkg=com.globe.gcash.android user=UserHandle{0} id=1 key=0|gcash|1)\n",
            "    android.title=String (GCash OTP)\n",
            "    android.text=String (Your OTP is 482910 for PHP 1,250.00 payment)\n",
        );
        let notifs = parsers::parse_notifications(notif_dump, Some("gcash"), None, false, 10);
        assert_eq!(notifs.len(), 1);
        assert_eq!(notifs[0]["extracted_codes"], json!(["482910"]));
        assert_eq!(notifs[0]["extracted_amounts"], json!(["PHP 1,250.00"]));

        let sms_raw =
            "Row: 0 address=GCash, body=Line1, comma\nLine2 OTP 993311, date=1700000000\n";
        let rows = parsers::parse_content_query(sms_raw, &["address", "body", "date"], 10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["address"], json!("GCash"));
        assert!(
            rows[0]["body"]
                .as_str()
                .unwrap()
                .contains("Line2 OTP 993311")
        );

        let pkgs = vec![
            "com.android.settings".to_string(),
            "com.globe.gcash.android".to_string(),
        ];
        assert_eq!(
            parsers::resolve_app_package("gcash", &pkgs).0.as_deref(),
            Some("com.globe.gcash.android")
        );

        let dev = parsers::parse_device_info(
            "JLN-LX1\nHUAWEI\n12\n31\narm64-v8a\n2024-01-01\nGlobe\n",
            "  level: 82\n  temperature: 315\n  status: 2\n  USB powered: true\n",
            "MemTotal:        8000000 kB\nMemAvailable:    4000000 kB\n",
            "Filesystem 1K-blocks Used Available Use% Mounted on\n/dev/data 104857600 52428800 52428800 50% /data\n",
            "    inet 192.168.1.42/24\n    SSID: \"HomeWiFi\"\n",
            "Physical size: 1080x2388\nPhysical density: 480\n",
            "3600.5 1200.0\n",
        );
        assert_eq!(dev["model"], json!("JLN-LX1"));
        assert_eq!(dev["battery"]["temperature_c"], json!(31.5));
        assert_eq!(dev["battery"]["level"], json!(82));
        assert_eq!(dev["network"]["wifi_ip"], json!("192.168.1.42"));

        let app = parsers::parse_app_info(
            "com.android.settings",
            "  versionName=12.0\n  versionCode=31\n  userId=1000\n  runtime permissions:\n    android.permission.CAMERA: granted=true\n",
            "4321",
            "priority=0\ncom.android.settings/.Settings\n",
        );
        assert_eq!(app["running"], json!(true));
        assert_eq!(app["pids"], json!([4321]));
        assert_eq!(
            app["launcher_activity"],
            json!("com.android.settings/.Settings")
        );

        let media = parsers::parse_media_sessions(
            "  package=com.spotify.music\n  active=true\n  state=PlaybackState {state=3}\n  metadata: description=Track A\n",
        );
        assert_eq!(media.len(), 1);
        assert_eq!(media[0]["playback_state"], json!("playing"));
    }

    #[test]
    fn v1_adb_tcp_mock_server_devices_persistent_shell_v2_and_sync() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();

        let srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let read_cmd = |s: &mut std::net::TcpStream| -> Option<String> {
                                let mut h = [0u8; 4];
                                s.read_exact(&mut h).ok()?;
                                let n = usize::from_str_radix(std::str::from_utf8(&h).ok()?, 16)
                                    .ok()?;
                                let mut b = vec![0u8; n];
                                s.read_exact(&mut b).ok()?;
                                Some(String::from_utf8_lossy(&b).into_owned())
                            };
                            let send_str = |s: &mut std::net::TcpStream, body: &str| {
                                let _ = s.write_all(b"OKAY");
                                let _ =
                                    s.write_all(format!("{:04x}{}", body.len(), body).as_bytes());
                            };
                            let Some(cmd) = read_cmd(&mut stream) else {
                                return;
                            };
                            if cmd == "host:devices-l" {
                                send_str(&mut stream, "MOCK123 device usb:1-1 model:MockPhone\n");
                                return;
                            }
                            if cmd.starts_with("host:transport:") {
                                let _ = stream.write_all(b"OKAY");
                                let Some(svc) = read_cmd(&mut stream) else {
                                    return;
                                };
                                if svc.starts_with("exec:sh -c") {
                                    let _ = stream.write_all(b"OKAY");
                                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                                    loop {
                                        let mut tok = String::new();
                                        let mut c = String::new();
                                        if reader.read_line(&mut tok).unwrap_or(0) == 0 {
                                            break;
                                        }
                                        if reader.read_line(&mut c).unwrap_or(0) == 0 {
                                            break;
                                        }
                                        let reply = format!("out:{}\n{}0\n", c.trim(), tok.trim());
                                        if stream.write_all(reply.as_bytes()).is_err() {
                                            break;
                                        }
                                    }
                                } else if svc.starts_with("shell,v2,raw:") {
                                    let _ = stream.write_all(b"OKAY");
                                    let payload = b"v2-ok";
                                    let mut pkt = vec![1u8];
                                    pkt.extend_from_slice(&(payload.len() as u32).to_le_bytes());
                                    pkt.extend_from_slice(payload);
                                    pkt.push(3u8);
                                    pkt.extend_from_slice(&1u32.to_le_bytes());
                                    pkt.push(0u8);
                                    let _ = stream.write_all(&pkt);
                                } else if svc == "sync:" {
                                    let _ = stream.write_all(b"OKAY");
                                    let mut sh = [0u8; 8];
                                    if stream.read_exact(&mut sh).is_ok() {
                                        let plen = u32::from_le_bytes([sh[4], sh[5], sh[6], sh[7]])
                                            as usize;
                                        let mut p = vec![0u8; plen];
                                        let _ = stream.read_exact(&mut p);
                                        if &sh[0..4] == b"STAT" {
                                            let mut resp = Vec::new();
                                            resp.extend_from_slice(b"STAT");
                                            resp.extend_from_slice(&0o100644u32.to_le_bytes());
                                            resp.extend_from_slice(&5u32.to_le_bytes());
                                            resp.extend_from_slice(&1000u32.to_le_bytes());
                                            let _ = stream.write_all(&resp);
                                        } else if &sh[0..4] == b"RECV" {
                                            let mut resp = Vec::new();
                                            resp.extend_from_slice(b"DATA");
                                            resp.extend_from_slice(&5u32.to_le_bytes());
                                            resp.extend_from_slice(b"hello");
                                            resp.extend_from_slice(b"DONE");
                                            resp.extend_from_slice(&0u32.to_le_bytes());
                                            let _ = stream.write_all(&resp);
                                        }
                                    }
                                }
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = AdbClient::with_endpoint("127.0.0.1", port);
        let devs = client.list_devices_fresh().unwrap();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].serial, "MOCK123");

        let r1 = client
            .shell_fast("MOCK123", "ping1", Duration::from_secs(2))
            .unwrap();
        let r2 = client
            .shell_fast("MOCK123", "ping2", Duration::from_secs(2))
            .unwrap();
        assert!(r1.via_persistent && r2.via_persistent);
        assert_eq!(r1.stdout.trim(), "out:ping1");
        assert_eq!(r2.stdout.trim(), "out:ping2");
        assert_eq!(
            client.stats.persistent_shell_hits.load(Ordering::Relaxed),
            2
        );

        let v2 = client
            .shell_v2("MOCK123", "hi", Duration::from_secs(2))
            .unwrap();
        assert_eq!(v2.stdout, "v2-ok");
        assert_eq!(v2.exit_code, 0);

        let st = client
            .sync_stat("MOCK123", "/tmp/a", Duration::from_secs(2))
            .unwrap();
        assert!(st.is_file());
        assert_eq!(st.size, 5);
        let pulled = client
            .sync_pull_bytes("MOCK123", "/tmp/a", Duration::from_secs(2))
            .unwrap();
        assert_eq!(pulled, b"hello");

        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
    }
}
