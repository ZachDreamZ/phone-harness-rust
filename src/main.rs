use base64::Engine;
use regex::Regex;
use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use rmcp::transport::stdio;
use rmcp::{ServiceExt, tool, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
    serial: String,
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

impl PhoneHarness {
    fn new() -> Self {
        let serial = Self::detect_serial();
        Self {
            inner: Arc::new(InnerState {
                serial,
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
            }),
        }
    }

    fn adb_bytes(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(adb_bin());
        if !self.inner.serial.is_empty() {
            cmd.arg("-s").arg(&self.inner.serial);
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
        if !self.inner.serial.is_empty() {
            cmd.arg("-s").arg(&self.inner.serial);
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
        if !self.inner.serial.is_empty() {
            cmd.arg("-s").arg(&self.inner.serial);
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
        let _ = self.shell("uiautomator dump /data/local/tmp/oc_dump.xml")?;
        self.shell("cat /data/local/tmp/oc_dump.xml")
    }

    async fn observe_fields(&self) -> Result<Observation, String> {
        let raw = self
            .phone_observe(Parameters(ObserveParams {
                filter_interactive_only: false,
                include_raw_image: false,
                include_som_image: false,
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
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ObserveParams {
    #[serde(default = "default_true")]
    filter_interactive_only: bool,
    #[serde(default)]
    include_raw_image: bool,
    #[serde(default)]
    include_som_image: bool,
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
struct ScreenshotParams {
    output_path: String,
    // Accepted for schema compatibility with the Python harness; SoM overlay is not implemented.
    #[serde(default)]
    #[allow(dead_code)]
    include_som: bool,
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

fn error_result(message: &str) -> String {
    json!({"status": "error", "message": message}).to_string()
}

fn ok_result(value: Value) -> String {
    json!({"status": "success", "result": value}).to_string()
}

#[tool_router(server_handler)]
impl PhoneHarness {
    #[tool(description = "Return connection status, hardware metadata, and diagnostics")]
    async fn phone_health_check(&self) -> String {
        let serial = if self.inner.serial.is_empty() {
            "unspecified".to_string()
        } else {
            self.inner.serial.clone()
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
            "is_connected": !self.inner.serial.is_empty(),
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
        ok_result(json!({
            "foreground_app": self.foreground_package(),
            "screen_size": format!("{}x{}", self.screen_size().0, self.screen_size().1),
            "keyboard_visible": false,
            "element_count": nodes.len(),
            "compact_dom": dom,
            "observation_generation": generation_number,
            "image_requested": params.include_raw_image || params.include_som_image
        }))
    }

    #[tool(description = "Tap an element by index, text, or coordinates")]
    async fn phone_tap(&self, Parameters(params): Parameters<TapParams>) -> String {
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
                    "selected": self.inner.serial == parts[0]
                }));
            }
        }
        ok_result(json!({
            "selected": self.inner.serial,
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
        if !self.inner.serial.is_empty() {
            cmd.arg("-s").arg(&self.inner.serial);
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
        let harness = self.clone();
        let stop_thread = stop.clone();
        let dir_thread = dir.clone();
        let fps_thread = params.fps.max(1.0);
        let handle = thread::spawn(move || {
            let interval = Duration::from_millis((1000.0 / fps_thread) as u64);
            let mut frame = 0u64;
            while !stop_thread.load(Ordering::SeqCst) {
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
        let pattern = format!("{}/frame_%05d.png", dir);
        let encode = Command::new("ffmpeg")
            .args([
                "-y",
                "-framerate",
                &fps.to_string(),
                "-i",
                &pattern,
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                &output,
            ])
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
                serial: "test-serial".to_string(),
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
}
