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
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn adb_bin() -> String {
    if let Ok(value) = std::env::var("PHONE_HARNESS_ADB") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    let bundled = r"D:\platform-tools\adb.exe";
    if std::path::Path::new(bundled).exists() {
        return bundled.to_string();
    }
    "adb".to_string()
}

#[derive(Clone, Debug)]
struct Element {
    text: String,
    desc: String,
    class: String,
    bounds: (i32, i32, i32, i32),
    clickable: bool,
    editable: bool,
    focusable: bool,
    checked: bool,
    scrollable: bool,
}

struct InnerState {
    serial: Mutex<String>,
    generation: AtomicU64,
    elements: Mutex<Vec<Element>>,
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
}

#[derive(Clone)]
struct PhoneHarness {
    inner: Arc<InnerState>,
}

fn unescape_xml(value: &str) -> String {
    let numeric = Regex::new(r"&#(\d+);").unwrap();
    let decoded = numeric.replace_all(value, |captures: &regex::Captures| {
        let code = captures
            .get(1)
            .unwrap()
            .as_str()
            .parse::<u32>()
            .unwrap_or(0);
        char::from_u32(code)
            .map(|ch| ch.to_string())
            .unwrap_or_default()
    });
    decoded
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn key_code(name: &str) -> Option<i32> {
    match name.to_uppercase().as_str() {
        "HOME" => Some(3),
        "BACK" => Some(4),
        "ENTER" => Some(66),
        "APP_SWITCH" => Some(187),
        "VOLUME_UP" => Some(24),
        "VOLUME_DOWN" => Some(25),
        "POWER" => Some(26),
        "DELETE" => Some(67),
        "TAB" => Some(61),
        "RECORD" => Some(208),
        "HEADSET_HOOK" | "HEADSETHOOK" => Some(79),
        "CALL" => Some(5),
        "ENDCALL" => Some(6),
        _ => None,
    }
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
        let serial = Self::detect_serial();
        Self {
            inner: Arc::new(InnerState {
                serial: Mutex::new(serial),
                generation: AtomicU64::new(0),
                elements: Mutex::new(Vec::new()),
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
        if let Ok(mut value) = self.inner.serial.lock() {
            *value = serial.trim().to_string();
        }
    }

    fn adb_bytes(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(adb_bin());
        let serial = self.current_serial();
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
        let mut cmd = Command::new(adb_bin());
        let serial = self.current_serial();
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
        self.inner.action_count.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut times) = self.inner.latencies.lock() {
            times.push(latency_ms);
        }
        if let Ok(path) = self.inner.recording_path.lock()
            && path.is_some()
            && let Ok(mut steps) = self.inner.trace_steps.lock()
        {
            steps.push(json!({
                "action": action,
                "latency_ms": latency_ms,
                "generation": self.inner.generation.load(Ordering::SeqCst)
            }));
        }
    }

    fn detect_serial() -> String {
        let output = Command::new(adb_bin()).arg("devices").arg("-l").output();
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

    fn adb(&self, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new(adb_bin());
        let serial = self.current_serial();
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
        self.adb(&["shell", command])
    }

    fn dump_xml(&self) -> Result<String, String> {
        let mut last_failure = DumpFailure::Other;
        let mut last_detail = String::new();
        for attempt in 1..=DUMP_MAX_ATTEMPTS {
            let dump = self.shell(&format!("uiautomator dump {}", DUMP_XML_PATH));
            let xml = self
                .shell(&format!("cat {}", DUMP_XML_PATH))
                .unwrap_or_default();
            last_detail = match &dump {
                Ok(text) | Err(text) => text.trim().to_string(),
            };
            let dump_ref = match &dump {
                Ok(text) => Ok(text.as_str()),
                Err(text) => Err(text.as_str()),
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

    async fn observe_fields(&self) -> Result<Observation, String> {
        let raw = self
            .phone_observe(Parameters(ObserveParams {
                filter_interactive_only: false,
                include_raw_image: false,
                include_som_image: false,
                ocr_fallback: false,
            }))
            .await;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("observe response parse failed: {}", e))?;
        if value.get("status").and_then(Value::as_str) != Some("success") {
            return Err(value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("observe failed")
                .to_string());
        }
        Ok(Observation {
            dom: value["result"]["compact_dom"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            package: value["result"]["foreground_app"]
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
        let attr_re = Regex::new(r#"([a-zA-Z_-]+)="([^"]*)""#).unwrap();
        let bounds_re = Regex::new(r"\[(-?\d+),(-?\d+)\]\[(-?\d+),(-?\d+)\]").unwrap();
        let mut nodes = Vec::new();
        for chunk in xml.split("<node ").skip(1) {
            let end = chunk.find('>').unwrap_or(chunk.len());
            let header = &chunk[..end];
            let mut attrs = std::collections::HashMap::new();
            for cap in attr_re.captures_iter(header) {
                attrs.insert(
                    cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string(),
                    unescape_xml(cap.get(2).map(|m| m.as_str()).unwrap_or("")),
                );
            }
            let bounds = attrs
                .get("bounds")
                .and_then(|b| bounds_re.captures(b))
                .map(|c| {
                    (
                        c.get(1).unwrap().as_str().parse::<i32>().unwrap_or(0),
                        c.get(2).unwrap().as_str().parse::<i32>().unwrap_or(0),
                        c.get(3).unwrap().as_str().parse::<i32>().unwrap_or(0),
                        c.get(4).unwrap().as_str().parse::<i32>().unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0, 0, 0));
            nodes.push(Element {
                text: attrs.get("text").cloned().unwrap_or_default(),
                desc: attrs.get("content-desc").cloned().unwrap_or_default(),
                class: attrs
                    .get("class")
                    .cloned()
                    .unwrap_or_else(|| "View".to_string()),
                bounds,
                clickable: attrs.get("clickable").map(|v| v == "true").unwrap_or(false),
                editable: attrs.get("editable").map(|v| v == "true").unwrap_or(false),
                focusable: attrs.get("focusable").map(|v| v == "true").unwrap_or(false),
                checked: attrs.get("checked").map(|v| v == "true").unwrap_or(false),
                scrollable: attrs
                    .get("scrollable")
                    .map(|v| v == "true")
                    .unwrap_or(false),
            });
        }
        nodes
    }

    fn compact_dom(nodes: &[Element], interactive_only: bool) -> String {
        let mut lines = Vec::new();
        for (idx, node) in nodes.iter().enumerate() {
            if interactive_only
                && !(node.clickable || node.editable || node.focusable || node.scrollable)
            {
                continue;
            }
            let label = if !node.text.is_empty() {
                node.text.clone()
            } else if !node.desc.is_empty() {
                node.desc.clone()
            } else {
                String::new()
            };
            let mut flags = Vec::new();
            if node.clickable {
                flags.push("clickable");
            }
            if node.editable {
                flags.push("editable");
            }
            if node.focusable {
                flags.push("focusable");
            }
            if node.checked {
                flags.push("checked");
            }
            if node.scrollable {
                flags.push("scrollable");
            }
            let (x1, y1, x2, y2) = node.bounds;
            lines.push(format!(
                "[{}] {} \"{}\" {{{},{},{},{}}} [{}]",
                idx + 1,
                node.class.rsplit('.').next().unwrap_or(&node.class),
                label.replace('\n', " "),
                x1,
                y1,
                x2,
                y2,
                flags.join(", ")
            ));
        }
        lines.join("\n")
    }

    fn foreground_package(&self) -> String {
        match self.shell("dumpsys window | grep mCurrentFocus") {
            Ok(text) => {
                let re = Regex::new(r"u0\s+([^\s/]+)/").unwrap();
                re.captures(&text)
                    .map(|c| c.get(1).unwrap().as_str().to_string())
                    .unwrap_or_default()
            }
            Err(_) => String::new(),
        }
    }

    fn screen_state(&self) -> ScreenState {
        let power = self.shell("dumpsys power").unwrap_or_default();
        let window = self.shell("dumpsys window").unwrap_or_default();
        parse_screen_state(&power, &window)
    }

    fn gate_input(&self, action: &str) -> Result<(), String> {
        match self.screen_state().blocked_reason() {
            Some(reason) => Err(format!("{} blocked: {}", action, reason)),
            None => Ok(()),
        }
    }

    fn screen_size(&self) -> (i32, i32) {
        let text = self.shell("wm size").unwrap_or_default();
        let re = Regex::new(r"(\d+)x(\d+)").unwrap();
        re.captures(&text)
            .map(|c| {
                (
                    c.get(1).unwrap().as_str().parse().unwrap_or(1080),
                    c.get(2).unwrap().as_str().parse().unwrap_or(2388),
                )
            })
            .unwrap_or((1080, 2388))
    }

    fn resolve_target(
        &self,
        index: Option<i32>,
        text: Option<String>,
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
        Err("no target: provide index, text, or x/y".to_string())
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
        let out = Command::new(&bin)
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
    x: Option<i32>,
    #[serde(default)]
    y: Option<i32>,
    #[serde(default)]
    observation_generation: Option<i32>,
    #[serde(default)]
    #[allow(dead_code)]
    confirm_destructive: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct TypeParams {
    text: String,
    #[serde(default)]
    index: Option<i32>,
    #[serde(default)]
    observation_generation: Option<i32>,
    #[serde(default = "default_true")]
    clear_existing: bool,
    #[serde(default)]
    press_enter: bool,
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
}

#[derive(Debug, Deserialize, JsonSchema)]
struct OpenAppParams {
    app_name: String,
    #[serde(default)]
    stop_existing: bool,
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
    app_package: Option<String>,
    #[serde(default = "default_timeout")]
    timeout_ms: i32,
    #[serde(default = "default_poll")]
    poll_interval_ms: i32,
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
    // Accepted for schema compatibility with the Python harness; SoM overlay is not implemented.
    #[serde(default)]
    #[allow(dead_code)]
    include_som: bool,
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
    let output = Command::new(adb_bin())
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
                    .chunks_exact(3)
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
            for chunk in pixels_raw.chunks_exact(2).take(pixels) {
                rgb.extend_from_slice(&[chunk[0], chunk[0], chunk[0]]);
            }
        }
        2 => rgb.extend_from_slice(&pixels_raw[..pixels * 3]),
        6 => {
            for chunk in pixels_raw.chunks_exact(4).take(pixels) {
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
    for (index, chunk) in image.rgb.chunks_exact(3).enumerate() {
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
    fn security_text(&self, command: &str, limit: usize) -> Result<String, String> {
        let text = self.shell(command)?;
        if text.len() > limit {
            Ok(text.chars().take(limit).collect())
        } else {
            Ok(text)
        }
    }

    fn controls_visible(&self) -> bool {
        if self
            .shell(&format!("uiautomator dump {}", DUMP_XML_PATH))
            .is_err()
        {
            return false;
        }
        let Ok(xml) = self.shell(&format!("cat {}", DUMP_XML_PATH)) else {
            return false;
        };
        if !is_usable_dump_xml(&xml) {
            return false;
        }
        Self::parse_nodes(&xml)
            .iter()
            .any(|node| !node.text.trim().is_empty() || node.clickable)
    }

    fn security_text_or(&self, command: &str, limit: usize, errors: &mut Vec<String>) -> String {
        match self.security_text(command, limit) {
            Ok(text) => text,
            Err(error) => {
                errors.push(format!("{} failed: {}", command, error));
                String::new()
            }
        }
    }

    fn build_security_report(
        &self,
        frames: &[SecurityFrame],
        source_invalid: Option<String>,
    ) -> SecurityReport {
        let mut errors: Vec<String> = Vec::new();
        let activity_dump = self.security_text_or(
            "dumpsys activity activities",
            SECURITY_DUMP_LIMIT,
            &mut errors,
        );
        let window_dump =
            self.security_text_or("dumpsys window windows", SECURITY_DUMP_LIMIT, &mut errors);
        let layer_list = self.security_text_or(
            "dumpsys SurfaceFlinger --list",
            SECURITY_DUMP_LIMIT,
            &mut errors,
        );
        let flinger_dump =
            self.security_text_or("dumpsys SurfaceFlinger", SURFACE_DUMP_LIMIT, &mut errors);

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
    Command::new(bin)
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn detect_tesseract() -> Option<String> {
    let bin = tesseract_bin();
    if probe_tesseract(&bin) {
        Some(bin)
    } else {
        None
    }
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

#[tool_router(server_handler)]
impl PhoneHarness {
    #[tool(description = "Return connection status, hardware metadata, and diagnostics")]
    async fn phone_health_check(&self) -> String {
        let active = self.current_serial();
        let connected = !active.is_empty();
        let serial = if connected {
            active
        } else {
            "unspecified".to_string()
        };
        let model = self.shell("getprop ro.product.model").unwrap_or_default();
        let version = self
            .shell("getprop ro.build.version.release")
            .unwrap_or_default();
        let (width, height) = self.screen_size();
        let battery = self.shell("dumpsys battery").unwrap_or_default();
        let level = Regex::new(r"level:\s*(\d+)")
            .unwrap()
            .captures(&battery)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().parse::<i32>().unwrap_or(-1))
            .unwrap_or(-1);
        ok_result(json!({
            "device_id": serial,
            "platform": "android",
            "model": model,
            "os_version": version,
            "screen_resolution": [width, height],
            "battery_level": level,
            "is_connected": connected,
            "capabilities": ["fast_screencap", "uiautomator_dump", "adb_input"]
        }))
    }

    #[tool(description = "Observe the current phone screen and return a compact indexed DOM")]
    async fn phone_observe(&self, Parameters(params): Parameters<ObserveParams>) -> String {
        let xml = match self.dump_xml() {
            Ok(v) => v,
            Err(e) => return error_result(&format!("uiautomator dump failed: {}", e)),
        };
        let nodes = Self::parse_nodes(&xml);
        let dom = Self::compact_dom(&nodes, params.filter_interactive_only);
        *self.inner.elements.lock().unwrap() = nodes.clone();
        let generation_number = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let accessibility_text_empty = !nodes
            .iter()
            .any(|node| !node.text.trim().is_empty() || !node.desc.trim().is_empty());
        let ocr = if params.ocr_fallback && accessibility_text_empty {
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
        ok_result(json!({
            "foreground_app": self.foreground_package(),
            "screen_size": format!("{}x{}", self.screen_size().0, self.screen_size().1),
            "keyboard_visible": false,
            "element_count": nodes.len(),
            "compact_dom": dom,
            "observation_generation": generation_number,
            "image_requested": params.include_raw_image || params.include_som_image,
            "ocr_fallback": ocr
        }))
    }

    #[tool(description = "Tap an element by index, text, or coordinates")]
    async fn phone_tap(&self, Parameters(params): Parameters<TapParams>) -> String {
        if let Err(e) = self.gate_input("tap") {
            return error_result(&e);
        }
        let target = self.resolve_target(
            params.index,
            params.text,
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
                self.record_action("tap", start.elapsed().as_millis() as u64);
                ok_result(json!({"action": "tap", "x": px, "y": py}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Type text into a focused or indexed field")]
    async fn phone_type(&self, Parameters(params): Parameters<TypeParams>) -> String {
        if let Err(e) = self.gate_input("type") {
            return error_result(&e);
        }
        if let Some(idx) = params.index
            && let Err(e) =
                self.resolve_target(Some(idx), None, None, None, params.observation_generation)
        {
            return error_result(&e);
        }
        if params.clear_existing {
            let clears = "67 ".repeat(40);
            let _ = self.shell(&format!("input keyevent 123 {}", clears));
        }
        let ascii_safe = params.text.chars().all(|c| {
            c.is_ascii_alphanumeric() || c.is_ascii_whitespace() || ".,!?-_@:/".contains(c)
        });
        let result = if ascii_safe {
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
        self.record_action("type", 0);
        ok_result(json!({"action": "type", "chars": params.text.chars().count()}))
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
        match self.shell(&format!(
            "input swipe {} {} {} {} {}",
            sx, sy, ex, ey, params.duration_ms
        )) {
            Ok(_) => {
                self.record_action("swipe", 0);
                ok_result(json!({"action": "swipe", "from": [sx, sy], "to": [ex, ey]}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Press a system key such as HOME or BACK")]
    async fn phone_press_key(&self, Parameters(params): Parameters<KeyParams>) -> String {
        if let Err(e) = self.gate_input("press") {
            return error_result(&e);
        }
        let code = match key_code(&params.key) {
            Some(code) => code,
            None => return error_result(&format!("unsupported key: {}", params.key)),
        };
        match self.shell(&format!("input keyevent {}", code)) {
            Ok(_) => {
                self.record_action("press_key", 0);
                ok_result(json!({"action": "press_key", "key": params.key}))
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

    #[tool(description = "Launch an Android app by package identifier")]
    async fn phone_open_app(&self, Parameters(params): Parameters<OpenAppParams>) -> String {
        if params.stop_existing {
            let _ = self.shell(&format!("am force-stop {}", params.app_name));
        }
        match self.shell(&format!(
            "monkey -p {} -c android.intent.category.LAUNCHER 1",
            params.app_name
        )) {
            Ok(_) => {
                self.record_action("open_app", 0);
                ok_result(json!({"action": "open_app", "package": params.app_name}))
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

    #[tool(description = "Poll locally until text or app conditions pass or time out")]
    async fn phone_wait_for(&self, Parameters(params): Parameters<WaitParams>) -> String {
        let deadline = Instant::now() + Duration::from_millis(params.timeout_ms.max(0) as u64);
        loop {
            let xml = self.dump_xml().unwrap_or_default();
            let nodes = Self::parse_nodes(&xml);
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
            if let Some(pkg) = &params.app_package
                && self.foreground_package() != *pkg
            {
                passed = false;
            }
            if passed {
                return ok_result(json!({"met": true}));
            }
            if Instant::now() >= deadline {
                return ok_result(json!({"met": false, "timeout_ms": params.timeout_ms}));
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
        let result = self.shell(&params.command);
        self.record_action("shell", start.elapsed().as_millis() as u64);
        match result {
            Ok(out) => ok_result(json!({"command": params.command, "output": out})),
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

    #[tool(description = "Read recent SMS messages from the inbox")]
    async fn phone_get_sms(&self, Parameters(params): Parameters<SmsParams>) -> String {
        // Fetch raw rows and filter/sort here. Device-side tail/grep is wrong on
        // providers that return newest rows first and grep exits non-zero on no match.
        let raw = match self
            .shell("content query --uri content://sms/inbox --projection address:body:date")
        {
            Ok(out) => out,
            Err(e) => return error_result(&e),
        };
        let re = Regex::new(r"address=(.*?), body=(.*), date=(\d+)").unwrap();
        let code_re = Regex::new(r"\b\d{6}\b").unwrap();
        let needle = params.filter.as_ref().map(|f| f.to_lowercase());
        let mut rows: Vec<(String, String, u64)> = Vec::new();
        for cap in re.captures_iter(&raw) {
            let address = cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let body = cap.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            let date = cap
                .get(3)
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            rows.push((address, body, date));
        }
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
                let code = code_re
                    .captures(&body)
                    .and_then(|c| c.get(0))
                    .map(|m| m.as_str().to_string());
                json!({"from": address, "body": body, "date": date, "code": code})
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
        let re = Regex::new(r"number=(.*?), duration=(.*?), type=(.*?), date=(\d+)").unwrap();
        let mut rows: Vec<(String, String, String, u64)> = Vec::new();
        for cap in re.captures_iter(&raw) {
            let number = cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let duration = cap.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            let kind = cap.get(3).map(|m| m.as_str()).unwrap_or("").to_string();
            let date = cap
                .get(4)
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            rows.push((number, duration, kind, date));
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row.3));
        let calls: Vec<Value> = rows
            .into_iter()
            .take(params.limit.max(1))
            .map(|(number, duration, kind, date)| {
                json!({"number": number, "duration": duration, "type": kind, "date": date})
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

    #[tool(description = "Capture a phone screenshot to a local file path")]
    async fn phone_save_screenshot(
        &self,
        Parameters(params): Parameters<ScreenshotParams>,
    ) -> String {
        let bytes = self
            .adb_bytes(&["exec-out", "screencap", "-p"])
            .unwrap_or_default();
        if bytes.len() < 100 {
            return error_result(
                "screencap returned no image data (secure window or unsupported device)",
            );
        }
        if let Some(parent) = std::path::Path::new(&params.output_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&params.output_path, &bytes) {
            Ok(_) => ok_result(json!({
                "saved_path": params.output_path,
                "bytes": bytes.len(),
                "som_annotated": false,
                "note": "raw framebuffer capture; SoM overlay not implemented in Rust build"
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

    #[tool(description = "Long-press an element by index, text, or coordinates")]
    async fn phone_long_press(&self, Parameters(params): Parameters<LongPressParams>) -> String {
        let target = self.resolve_target(
            params.index,
            params.text,
            params.x,
            params.y,
            params.observation_generation,
        );
        let (x, y) = match target {
            Ok(v) => v,
            Err(e) => return error_result(&e),
        };
        let start = Instant::now();
        let result = self.shell(&format!(
            "input swipe {} {} {} {} {}",
            x,
            y,
            x,
            y,
            params.duration_ms.max(100)
        ));
        self.record_action("long_press", start.elapsed().as_millis() as u64);
        match result {
            Ok(_) => ok_result(
                json!({"action": "long_press", "x": x, "y": y, "duration_ms": params.duration_ms}),
            ),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Double-tap an element by index, text, or coordinates")]
    async fn phone_double_tap(&self, Parameters(params): Parameters<DoubleTapParams>) -> String {
        let target = self.resolve_target(
            params.index,
            params.text,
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
        self.record_action("double_tap", start.elapsed().as_millis() as u64);
        match (first, second) {
            (Ok(_), Ok(_)) => ok_result(json!({"action": "double_tap", "x": x, "y": y})),
            (Err(e), _) | (_, Err(e)) => error_result(&e),
        }
    }

    #[tool(description = "Report step budget usage, latency, and efficiency for this session")]
    async fn phone_efficiency_report(
        &self,
        Parameters(params): Parameters<EfficiencyParams>,
    ) -> String {
        let used = self.inner.action_count.load(Ordering::SeqCst) as i32;
        let times = self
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
        let score = if used <= 0 {
            1.0
        } else {
            params.optimal_steps.max(1) as f64 / used as f64
        };
        ok_result(json!({
            "steps_used": used,
            "steps_remaining": (20 - used).max(0),
            "average_latency_ms": avg,
            "efficiency_score": score
        }))
    }

    #[tool(description = "Wait until the screen content stops changing")]
    async fn phone_wait_for_settle(&self, Parameters(params): Parameters<SettleParams>) -> String {
        let deadline = Instant::now()
            + Duration::from_millis((params.max_wait_seconds.max(0.0) * 1000.0) as u64);
        let mut previous = self.dump_xml().unwrap_or_default();
        let mut settled = true;
        loop {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let current = self.dump_xml().unwrap_or_default();
            let _different = current != previous;
            let ratio = if previous.len().max(1) < current.len() {
                (current.len() - previous.len()) as f64 / previous.len().max(1) as f64
            } else if current.len() < previous.len() {
                (previous.len() - current.len()) as f64 / previous.len().max(1) as f64
            } else {
                0.0
            };
            previous = current;
            if ratio <= params.settle_threshold.max(0.0) {
                break;
            }
            settled = false;
            if Instant::now() >= deadline {
                break;
            }
        }
        ok_result(json!({
            "is_settled": settled,
            "method": "ui_hierarchy_stability",
            "note": "DOM-based approximation; perceptual image diff not implemented in Rust build"
        }))
    }

    #[tool(description = "Wait for the observed DOM to stay unchanged for bounded polls")]
    async fn phone_wait_stable(&self, Parameters(params): Parameters<StableParams>) -> String {
        let required = params.stable_polls.clamp(1, MAX_STABLE_POLLS) as u32;
        let timeout = bounded_timeout(params.timeout_ms);
        let poll = bounded_poll(params.poll_interval_ms);
        let started = Instant::now();
        let mut previous = match self.observe_fields().await {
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
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            tokio::time::sleep(poll).await;
            let current = match self.observe_fields().await {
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
                    "method": "compact_dom",
                    "polls": polls,
                    "elapsed_ms": started.elapsed().as_millis() as u64
                }));
            }
            if started.elapsed() >= timeout {
                return ok_result(json!({
                    "stable": false,
                    "reason": "timeout",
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

    #[tool(description = "Replay a recorded interaction trace")]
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
            let px = step.get("x").and_then(|v| v.as_i64()).map(|v| v as i32);
            let py = step.get("y").and_then(|v| v.as_i64()).map(|v| v as i32);
            let target = self.resolve_target(
                idx,
                if params.enable_self_healing {
                    txt
                } else {
                    None
                },
                px,
                py,
                None,
            );
            let ok = match target {
                Ok((x, y)) => {
                    let cmd = if action == "long_press" {
                        format!("input swipe {} {} {} {} 800", x, y, x, y)
                    } else {
                        format!("input tap {} {}", x, y)
                    };
                    self.shell(&cmd).is_ok()
                }
                Err(_) => false,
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

    #[tool(description = "Explore an app screen graph and write a QA audit report")]
    async fn phone_crawl_app(&self, Parameters(params): Parameters<CrawlParams>) -> String {
        let package = params
            .target_package
            .unwrap_or_else(|| self.foreground_package());
        let _ = self.shell(&format!(
            "monkey -p {} -c android.intent.category.LAUNCHER 1",
            package
        ));
        tokio::time::sleep(Duration::from_millis(600)).await;
        let destructive = [
            "factory reset",
            "erase all",
            "wipe data",
            "delete account",
            "uninstall",
        ];
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        let mut screens = 0;
        let mut steps = 0;
        queue.push_back("__start__".to_string());
        while steps < params.step_budget && screens < params.max_depth && !queue.is_empty() {
            let _ = queue.pop_front();
            let xml = self.dump_xml().unwrap_or_default();
            let hash = format!("{:x}", xml.len());
            if visited.contains(&hash) {
                continue;
            }
            visited.insert(hash);
            screens += 1;
            let nodes = Self::parse_nodes(&xml);
            let mut next = None;
            for node in &nodes {
                if !node.clickable {
                    continue;
                }
                let label = format!("{} {}", node.text, node.desc);
                if destructive
                    .iter()
                    .any(|word| label.to_lowercase().contains(word))
                {
                    continue;
                }
                let (x, y) = bounds_center(node.bounds);
                next = Some((x, y, label));
                break;
            }
            if let Some((x, y, label)) = next {
                let start = Instant::now();
                let _ = self.shell(&format!("input tap {} {}", x, y));
                self.record_action("crawl_step", start.elapsed().as_millis() as u64);
                steps += 1;
                queue.push_back(label);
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

    #[tool(description = "List connected ADB devices with their state")]
    async fn phone_list_devices(&self) -> String {
        let selected = self.current_serial();
        let text = Command::new(adb_bin())
            .arg("devices")
            .arg("-l")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        let mut devices = Vec::new();
        for line in text.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                devices.push(json!({
                    "serial": parts[0],
                    "state": parts[1],
                    "model": parts.iter().find(|p| p.starts_with("model:")).map(|p| &p[6..]).unwrap_or(""),
                    "transport": if parts[0].contains(':') && !line.contains("usb:") { "wifi" } else { "usb" },
                    "selected": selected == parts[0]
                }));
            }
        }
        ok_result(json!({
            "selected": selected,
            "devices": devices,
            "count": devices.len()
        }))
    }

    #[tool(description = "List installed third-party app packages")]
    async fn phone_list_apps(&self) -> String {
        match self.shell("cmd package list packages -3") {
            Ok(text) => {
                let apps: Vec<&str> = text
                    .lines()
                    .filter_map(|l| l.strip_prefix("package:"))
                    .collect();
                ok_result(json!({"packages": apps, "count": apps.len()}))
            }
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Get the currently foreground app package")]
    async fn phone_get_foreground_app(&self) -> String {
        ok_result(json!({"package": self.foreground_package()}))
    }

    #[tool(description = "Force-stop an app by package name")]
    async fn phone_terminate_app(&self, Parameters(params): Parameters<PackageParams>) -> String {
        match self.shell(&format!("am force-stop {}", params.package)) {
            Ok(_) => ok_result(json!({"terminated": params.package})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Install an APK from a local filesystem path")]
    async fn phone_install_app(&self, Parameters(params): Parameters<InstallParams>) -> String {
        let mut cmd = Command::new(adb_bin());
        let serial = self.current_serial();
        if !serial.is_empty() {
            cmd.arg("-s").arg(&serial);
        }
        let out = cmd.arg("install").arg("-r").arg(&params.path).output();
        match out {
            Ok(o) if o.status.success() => ok_result(json!({"installed": params.path})),
            Ok(o) => error_result(String::from_utf8_lossy(&o.stdout).trim()),
            Err(e) => error_result(&e.to_string()),
        }
    }

    #[tool(description = "Uninstall an app by package name")]
    async fn phone_uninstall_app(&self, Parameters(params): Parameters<PackageParams>) -> String {
        match self.shell(&format!("pm uninstall {}", params.package)) {
            Ok(text) => ok_result(json!({"uninstalled": params.package, "result": text})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Clear all data for an app package")]
    async fn phone_clear_app_data(&self, Parameters(params): Parameters<PackageParams>) -> String {
        match self.shell(&format!("pm clear {}", params.package)) {
            Ok(text) => ok_result(json!({"cleared": params.package, "result": text})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Read Android logcat with optional filter")]
    async fn phone_get_device_logs(&self, Parameters(params): Parameters<LogsParams>) -> String {
        let mut command = format!("logcat -d -t {}", params.lines.max(1));
        if let Some(filter) = &params.filter
            && !filter.is_empty()
        {
            command.push_str(&format!(" | grep {}", shell_quote(filter)));
        }
        match self.shell(&command) {
            Ok(text) => ok_result(json!({"lines": text.lines().count(), "log": text})),
            Err(e) => error_result(&e),
        }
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

    #[tool(description = "Run multiple phone actions in one call")]
    async fn phone_batch(&self, Parameters(params): Parameters<BatchParams>) -> String {
        let mut results = Vec::new();
        for step in &params.steps {
            let name = step
                .get("tool")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = step.get("args");
            let get = |key: &str| args.and_then(|a| a.get(key));
            let num = |key: &str| get(key).and_then(|v| v.as_i64()).map(|v| v as i32);
            let text = |key: &str| get(key).and_then(|v| v.as_str()).map(|v| v.to_string());
            let outcome = match name.as_str() {
                "tap" | "long_press" => {
                    let target = self.resolve_target(
                        num("index"),
                        text("text"),
                        num("x"),
                        num("y"),
                        num("observation_generation"),
                    );
                    match target {
                        Ok((x, y)) => {
                            let cmd = if name == "long_press" {
                                format!("input swipe {} {} {} {} 800", x, y, x, y)
                            } else {
                                format!("input tap {} {}", x, y)
                            };
                            self.shell(&cmd)
                                .map(|_| json!({"ok": true, "x": x, "y": y}))
                        }
                        Err(e) => Err(e),
                    }
                }
                "press_key" => {
                    let key = text("key").unwrap_or_default().to_uppercase();
                    match key_code(&key) {
                        Some(code) => self
                            .shell(&format!("input keyevent {}", code))
                            .map(|_| json!({"ok": true, "key": key})),
                        None => Err(format!("unsupported key: {}", key)),
                    }
                }
                "swipe" => {
                    let cmd = match (num("start_x"), num("start_y"), num("end_x"), num("end_y")) {
                        (Some(a), Some(b), Some(c), Some(d)) => {
                            format!("input swipe {} {} {} {} 250", a, b, c, d)
                        }
                        _ => {
                            let (w, h) = self.screen_size();
                            match text("direction").unwrap_or_default().as_str() {
                                "down" => format!(
                                    "input swipe {} {} {} {} 250",
                                    w / 2,
                                    h / 3,
                                    w / 2,
                                    h / 3 + 600
                                ),
                                "left" => format!(
                                    "input swipe {} {} {} {} 250",
                                    w * 3 / 4,
                                    h / 2,
                                    w * 3 / 4 - 600,
                                    h / 2
                                ),
                                "right" => format!(
                                    "input swipe {} {} {} {} 250",
                                    w / 4,
                                    h / 2,
                                    w / 4 + 600,
                                    h / 2
                                ),
                                _ => format!(
                                    "input swipe {} {} {} {} 250",
                                    w / 2,
                                    h * 2 / 3,
                                    w / 2,
                                    h * 2 / 3 - 600
                                ),
                            }
                        }
                    };
                    self.shell(&cmd).map(|_| json!({"ok": true}))
                }
                "type" => {
                    let value = text("text").unwrap_or_default();
                    self.shell(&format!("cmd clipboard set {}", shell_quote(&value)))
                        .and_then(|_| self.shell("input keyevent 279"))
                        .map(|_| json!({"ok": true, "chars": value.chars().count()}))
                }
                "delay" => {
                    tokio::time::sleep(Duration::from_millis(
                        num("ms").unwrap_or(100).max(0) as u64
                    ))
                    .await;
                    Ok(json!({"ok": true}))
                }
                _ => Err(format!("unsupported batch tool: {}", name)),
            };
            self.record_action("batch_step", 0);
            let (ok_value, error_text) = match outcome {
                Ok(value) => (Some(value), None),
                Err(message) => (None, Some(message)),
            };
            results.push(json!({"tool": name, "result": ok_value, "error": error_text}));
        }
        let dom = if params.list_elements {
            let xml = self.dump_xml().unwrap_or_default();
            Self::compact_dom(&Self::parse_nodes(&xml), true)
        } else {
            String::new()
        };
        ok_result(json!({"steps": results.len(), "results": results, "compact_dom": dom}))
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
        let rotation = self
            .shell("settings get system user_rotation")
            .unwrap_or_default();
        let window = self
            .shell("dumpsys window | grep mCurrentRotation")
            .unwrap_or_default();
        let name = match rotation.trim() {
            "1" | "3" => "landscape",
            _ => "portrait",
        };
        ok_result(json!({
            "orientation": name,
            "user_rotation": rotation.trim(),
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
        let _ = self.shell("settings put system accelerometer_rotation 0");
        match self.shell(&format!("settings put system user_rotation {}", value)) {
            Ok(_) => ok_result(json!({"orientation": params.orientation, "user_rotation": value})),
            Err(e) => error_result(&e),
        }
    }

    #[tool(description = "Override device GPS location with a mock provider")]
    async fn phone_set_location(&self, Parameters(params): Parameters<LocationParams>) -> String {
        let _ = self.shell("appops set 2000 android:mock_location allow");
        let _ = self.shell("cmd location providers add-test-provider oc-mock --supportsAltitude");
        let _ = self.shell("cmd location providers set-test-provider-enabled oc-mock true");
        let mut command = format!(
            "cmd location providers set-test-provider-location oc-mock --location {},{}",
            params.latitude, params.longitude
        );
        if let Some(accuracy) = params.accuracy {
            command.push_str(&format!(" --accuracy {}", accuracy));
        }
        match self.shell(&command) {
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
        let encode = Command::new("ffmpeg")
            .args(watch_ffmpeg_args(&dir, fps, &output))
            .output();
        let result = match encode {
            Ok(o) if o.status.success() => {
                let bytes = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
                ok_result(
                    json!({"status": "screen_recording_stopped", "output_path": output, "frames": frames, "bytes": bytes}),
                )
            }
            Ok(o) => error_result(
                &String::from_utf8_lossy(&o.stderr)
                    .chars()
                    .rev()
                    .take(400)
                    .collect::<String>(),
            ),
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
        let output = Command::new(adb_bin())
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
        let output = Command::new(adb_bin())
            .arg("connect")
            .arg(&endpoint)
            .output();
        let output = match output {
            Ok(value) => value,
            Err(e) => return error_result(&format!("adb connect failed: {}", e)),
        };
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let lowered = text.to_lowercase();
        let connected = lowered.contains("connected to") || lowered.contains("already connected");
        if !output.status.success() || lowered.contains("failed to connect") || !connected {
            return error_result(text.trim());
        }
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
        let mut cmd = Command::new(watch_python());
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
            }),
        }
    }

    fn element(text: &str, bounds: (i32, i32, i32, i32), clickable: bool) -> Element {
        Element {
            text: text.to_string(),
            desc: String::new(),
            class: "android.widget.TextView".to_string(),
            bounds,
            clickable,
            editable: false,
            focusable: clickable,
            checked: false,
            scrollable: false,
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
}
