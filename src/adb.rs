//! High-speed native ADB TCP wire protocol client (`127.0.0.1:5037`),
//! persistent shell worker pool, structured `shell,v2,raw` execution,
//! direct `sync:` file transfers, per-device metadata caching, and
//! Windows `CREATE_NO_WINDOW` process launching.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default ADB daemon address.
const DEFAULT_ADB_HOST: &str = "127.0.0.1";
const DEFAULT_ADB_PORT: u16 = 5037;

/// Maximum idle persistent shell workers kept per serial.
const MAX_WORKERS_PER_SERIAL: usize = 4;

/// Maximum chunk size allowed by ADB `sync:` SEND packets.
const SYNC_CHUNK_SIZE: usize = 64 * 1024;

/// TTL for cached `host:devices-l` snapshots.
const DEVICES_CACHE_TTL: Duration = Duration::from_millis(450);

/// TTL for cached screen awake/lock state (invalidated immediately on wake/power/error).
const SCREEN_STATE_TTL: Duration = Duration::from_millis(2000);

/// TTL for cached display size & density (invalidated on orientation change).
const SCREEN_SIZE_TTL: Duration = Duration::from_secs(30);

/// TTL for cached installed package lists (invalidated on install/uninstall).
const PACKAGES_CACHE_TTL: Duration = Duration::from_secs(15);

/// Monotonic sentinel counter to prevent command-output collisions.
static SENTINEL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Cached resolved path to `adb` executable for rare CLI fallback / server startup.
static RESOLVED_ADB: OnceLock<String> = OnceLock::new();

/// Spawn a `Command` with `CREATE_NO_WINDOW` on Windows so MCP servers never
/// flash visible console/terminal windows.
pub fn new_command(program: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

/// Resolve the local `adb` binary path (respecting `PHONE_HARNESS_ADB` first,
/// then standard install paths and `PATH`).
pub fn adb_bin() -> String {
    if let Ok(value) = std::env::var("PHONE_HARNESS_ADB") {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    RESOLVED_ADB
        .get_or_init(|| {
            let candidates = [
                r"D:\platform-tools\adb.exe".to_string(),
                std::env::var("LOCALAPPDATA")
                    .map(|p| format!(r"{}\Android\Sdk\platform-tools\adb.exe", p))
                    .unwrap_or_default(),
                std::env::var("USERPROFILE")
                    .map(|p| format!(r"{}\.local\bin\adb.exe", p))
                    .unwrap_or_default(),
            ];
            for path in &candidates {
                if !path.is_empty() && Path::new(path).is_file() {
                    return path.clone();
                }
            }
            "adb".to_string()
        })
        .clone()
}

/// Resolve the ADB TCP server host and port from environment variables.
pub fn adb_server_addr() -> (String, u16) {
    if let Ok(sock) = std::env::var("ADB_SERVER_SOCKET") {
        let trimmed = sock.trim();
        if let Some(rest) = trimmed.strip_prefix("tcp:")
            && let Some((host, port_s)) = rest.rsplit_once(':')
            && let Ok(port) = port_s.parse::<u16>()
        {
            let h = if host.is_empty() {
                DEFAULT_ADB_HOST
            } else {
                host
            };
            return (h.to_string(), port);
        }
    }
    let port = std::env::var("ANDROID_ADB_SERVER_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_ADB_PORT);
    (DEFAULT_ADB_HOST.to_string(), port)
}

/// Output from a shell execution with exact exit code and separated stdout/stderr when available.
#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub via_persistent: bool,
}

impl ShellOutput {
    pub fn combined_trimmed(&self) -> String {
        if self.stderr.is_empty() {
            self.stdout.trim_end().to_string()
        } else if self.stdout.is_empty() {
            self.stderr.trim_end().to_string()
        } else {
            format!("{}\n{}", self.stdout.trim_end(), self.stderr.trim_end())
        }
    }
}

/// A device reported by `host:devices-l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedDevice {
    pub serial: String,
    pub state: String,
    pub details: String,
    pub is_usb: bool,
}

pub enum DeviceLookup {
    AllowCached,
    Fresh,
}

/// File metadata returned by ADB `sync:STAT` or `sync:LIST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncEntry {
    pub name: String,
    pub mode: u32,
    pub size: u32,
    pub mtime: u32,
}

impl SyncEntry {
    pub fn is_dir(&self) -> bool {
        (self.mode & 0o170000) == 0o040000
    }

    pub fn is_file(&self) -> bool {
        (self.mode & 0o170000) == 0o100000
    }

    pub fn is_symlink(&self) -> bool {
        (self.mode & 0o170000) == 0o120000
    }

    pub fn exists(&self) -> bool {
        self.mode != 0 || self.size != 0 || self.mtime != 0
    }
}

/// Cached screen awake/lock snapshot.
#[derive(Debug, Clone, Copy)]
pub struct CachedScreenState {
    pub awake: bool,
    pub locked: bool,
    pub captured_at: Instant,
}

/// Cached display geometry.
#[derive(Debug, Clone, Copy)]
pub struct CachedDisplay {
    pub width: i32,
    pub height: i32,
    pub density: i32,
    pub captured_at: Instant,
}

/// Cached static device properties for fast health checks.
#[derive(Debug, Clone)]
pub struct CachedProps {
    pub model: String,
    pub manufacturer: String,
    pub android_version: String,
    pub sdk_int: i32,
    pub abi: String,
}

/// Live transport & cache efficiency counters.
#[derive(Debug, Default)]
pub struct TransportStats {
    pub tcp_calls: AtomicU64,
    pub persistent_shell_hits: AtomicU64,
    pub shell_v2_calls: AtomicU64,
    pub sync_transfers: AtomicU64,
    pub cli_fallbacks: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub parallel_batches: AtomicU64,
}

impl TransportStats {
    pub fn snapshot(&self) -> serde_json::Value {
        let hits = self.cache_hits.load(Ordering::Relaxed);
        let misses = self.cache_misses.load(Ordering::Relaxed);
        let hit_rate = if hits + misses > 0 {
            (hits as f64 / (hits + misses) as f64 * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let tcp = self.tcp_calls.load(Ordering::Relaxed);
        let persistent = self.persistent_shell_hits.load(Ordering::Relaxed);
        let cli = self.cli_fallbacks.load(Ordering::Relaxed);
        serde_json::json!({
            "transport": "adb_tcp_persistent",
            "tcp_calls": tcp,
            "persistent_shell_hits": persistent,
            "shell_v2_calls": self.shell_v2_calls.load(Ordering::Relaxed),
            "sync_transfers": self.sync_transfers.load(Ordering::Relaxed),
            "cli_fallbacks": cli,
            "process_spawns_avoided": tcp.saturating_add(persistent),
            "cache_hits": hits,
            "cache_misses": misses,
            "cache_hit_rate_pct": hit_rate,
            "parallel_batches": self.parallel_batches.load(Ordering::Relaxed),
        })
    }
}

/// A warm persistent `exec:sh -c` connection to a specific device serial.
struct PersistentWorker {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl PersistentWorker {
    fn open(host: &str, port: u16, serial: &str, timeout: Duration) -> Result<Self, String> {
        let mut stream = connect_tcp(host, port, timeout)?;
        select_transport(&mut stream, serial)?;
        // Non-interactive shell loop reading `<token>\n<command>\n` from stdin.
        // Zero PTY overhead, zero prompt echo, zero CRLF mangling, exact `$?`.
        let service = r#"exec:sh -c 'while IFS= read -r __t && IFS= read -r __c; do eval "$__c" 2>&1; printf "\n%s%d\n" "$__t" $?; done'"#;
        adb_request(&mut stream, service)?;
        Ok(Self {
            stream,
            buf: Vec::with_capacity(8192),
        })
    }

    fn run(&mut self, cmd: &str, timeout: Duration) -> Result<(String, i32), String> {
        let _ = self.stream.set_read_timeout(Some(timeout));
        let _ = self.stream.set_write_timeout(Some(timeout));
        let seq = SENTINEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("__PH_END_{}_{}__", std::process::id(), seq);
        let mut payload = Vec::with_capacity(token.len() + cmd.len() + 2);
        payload.extend_from_slice(token.as_bytes());
        payload.push(b'\n');
        payload.extend_from_slice(cmd.as_bytes());
        payload.push(b'\n');
        self.stream
            .write_all(&payload)
            .map_err(|e| format!("persistent shell write failed: {}", e))?;

        let mut needle = Vec::with_capacity(token.len() + 1);
        needle.push(b'\n');
        needle.extend_from_slice(token.as_bytes());

        self.buf.clear();
        let mut chunk = [0u8; 16384];
        let mut search_from = 0usize;
        loop {
            let n = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("persistent shell read failed: {}", e))?;
            if n == 0 {
                return Err("persistent shell closed unexpectedly".to_string());
            }
            self.buf.extend_from_slice(&chunk[..n]);
            let scan_start = search_from.saturating_sub(needle.len());
            if let Some(rel) = find_subslice(&self.buf[scan_start..], &needle) {
                let idx = scan_start + rel;
                let after = idx + needle.len();
                if let Some(nl_rel) = self.buf[after..].iter().position(|&b| b == b'\n') {
                    let rc_bytes = &self.buf[after..after + nl_rel];
                    let rc_str = std::str::from_utf8(rc_bytes).unwrap_or("0").trim();
                    let exit_code = rc_str.parse::<i32>().unwrap_or(0);
                    let raw_out = String::from_utf8_lossy(&self.buf[..idx]).into_owned();
                    let cleaned = normalize_crlf(raw_out);
                    return Ok((cleaned, exit_code));
                }
            }
            search_from = self.buf.len();
        }
    }
}

/// Per-serial cache bundle.
#[derive(Default)]
struct PerDeviceCache {
    screen_state: Option<CachedScreenState>,
    display: Option<CachedDisplay>,
    props: Option<CachedProps>,
    packages_third_party: Option<(Vec<String>, Instant)>,
    packages_all: Option<(Vec<String>, Instant)>,
}

/// Shared native ADB TCP client + persistent shell pool + caches.
pub struct AdbClient {
    host: String,
    port: u16,
    auto_start_daemon: bool,
    workers: Mutex<HashMap<String, VecDeque<PersistentWorker>>>,
    devices_cache: Mutex<Option<(Vec<ConnectedDevice>, Instant)>>,
    device_caches: Mutex<HashMap<String, PerDeviceCache>>,
    pub stats: Arc<TransportStats>,
}

impl AdbClient {
    pub fn new() -> Self {
        let (host, port) = adb_server_addr();
        Self {
            host,
            port,
            auto_start_daemon: true,
            workers: Mutex::new(HashMap::new()),
            devices_cache: Mutex::new(None),
            device_caches: Mutex::new(HashMap::new()),
            stats: Arc::new(TransportStats::default()),
        }
    }

    #[cfg(test)]
    pub fn with_endpoint(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            auto_start_daemon: false,
            workers: Mutex::new(HashMap::new()),
            devices_cache: Mutex::new(None),
            device_caches: Mutex::new(HashMap::new()),
            stats: Arc::new(TransportStats::default()),
        }
    }

    fn connect(&self, timeout: Duration) -> Result<TcpStream, String> {
        match connect_tcp(&self.host, self.port, timeout) {
            Ok(stream) => Ok(stream),
            Err(first_err) => {
                if !self.auto_start_daemon {
                    return Err(first_err);
                }
                // Try starting the ADB server silently once (CREATE_NO_WINDOW).
                let _ = new_command(&adb_bin()).arg("start-server").output();
                connect_tcp(&self.host, self.port, timeout)
                    .map_err(|e| format!("adb daemon unreachable ({}): {}", first_err, e))
            }
        }
    }

    /// Query `host:devices-l` over direct TCP (~1–3 ms).
    pub fn list_devices_fresh(&self) -> Result<Vec<ConnectedDevice>, String> {
        self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(Duration::from_secs(4))?;
        adb_request(&mut stream, "host:devices-l")?;
        let text = read_adb_string(&mut stream)?;
        let parsed = parse_devices_l(&text);
        if let Ok(mut guard) = self.devices_cache.lock() {
            *guard = Some((parsed.clone(), Instant::now()));
        }
        Ok(parsed)
    }

    /// Cached `host:devices-l` lookup (450ms TTL).
    pub fn list_devices_cached(&self) -> Result<Vec<ConnectedDevice>, String> {
        if let Ok(guard) = self.devices_cache.lock()
            && let Some((list, ts)) = guard.as_ref()
            && ts.elapsed() < DEVICES_CACHE_TTL
        {
            self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(list.clone());
        }
        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        self.list_devices_fresh()
    }

    /// Invalidate cached device list and drop idle workers for a serial.
    pub fn invalidate_device(&self, serial: &str) {
        if let Ok(mut guard) = self.devices_cache.lock() {
            *guard = None;
        }
        if let Ok(mut workers) = self.workers.lock() {
            workers.remove(serial);
        }
        if let Ok(mut caches) = self.device_caches.lock() {
            caches.remove(serial);
        }
    }

    /// Resolve a usable online serial, auto-healing stale/empty serials cleanly.
    pub fn resolve_online_serial(
        &self,
        preferred: &str,
        pinned: bool,
        lookup: DeviceLookup,
    ) -> Result<String, String> {
        let devices = match lookup {
            DeviceLookup::Fresh => self.list_devices_fresh()?,
            DeviceLookup::AllowCached => {
                let cached = self.list_devices_cached()?;
                if cached
                    .iter()
                    .any(|d| d.state == "device" && (preferred.is_empty() || d.serial == preferred))
                {
                    cached
                } else {
                    // Refresh once before declaring a selected device missing or switching.
                    self.list_devices_fresh()?
                }
            }
        };
        let online: Vec<&ConnectedDevice> =
            devices.iter().filter(|d| d.state == "device").collect();
        if preferred.is_empty() && !online.is_empty() {
            return Ok(pick_best_device(&online));
        }
        if online.iter().any(|d| d.serial == preferred) {
            return Ok(preferred.to_string());
        }
        if !pinned && online.len() == 1 {
            return Ok(online[0].serial.clone());
        }
        if let Some(device) = devices.iter().find(|d| d.serial == preferred) {
            return Err(format!("device '{preferred}' is {}", device.state));
        }
        let reason = if preferred.is_empty() {
            "no online ADB devices found".to_string()
        } else {
            format!("device '{preferred}' not found")
        };
        if devices.is_empty() {
            return Err(reason);
        }
        let available = devices
            .iter()
            .map(|d| format!("{} ({})", d.serial, d.state))
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!("{reason} (available: {available})"))
    }

    /// Run a fast shell command using the persistent `exec:sh -c` worker pool.
    /// Multiline commands automatically use a one-shot `exec:` stream so line framing stays pure.
    pub fn shell_fast(
        &self,
        serial: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<ShellOutput, String> {
        if command.contains('\n') || command.contains('\r') {
            return self.shell_v2(serial, command, timeout);
        }

        // Try reusing a warm persistent worker first.
        let cached_worker = self
            .workers
            .lock()
            .ok()
            .and_then(|mut map| map.get_mut(serial).and_then(VecDeque::pop_front));

        if let Some(mut worker) = cached_worker {
            match worker.run(command, timeout) {
                Ok((stdout, exit_code)) => {
                    self.stats
                        .persistent_shell_hits
                        .fetch_add(1, Ordering::Relaxed);
                    self.return_worker(serial, worker);
                    return Ok(ShellOutput {
                        stdout,
                        stderr: String::new(),
                        exit_code,
                        via_persistent: true,
                    });
                }
                Err(_) => {
                    // Worker died or timed out; drop it and open a fresh one below.
                }
            }
        }

        // Open a new persistent worker and run the command.
        if let Ok(mut worker) = PersistentWorker::open(&self.host, self.port, serial, timeout) {
            self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
            match worker.run(command, timeout) {
                Ok((stdout, exit_code)) => {
                    self.stats
                        .persistent_shell_hits
                        .fetch_add(1, Ordering::Relaxed);
                    self.return_worker(serial, worker);
                    return Ok(ShellOutput {
                        stdout,
                        stderr: String::new(),
                        exit_code,
                        via_persistent: true,
                    });
                }
                Err(e) => {
                    // If the device disconnected, surface that instead of falling back blindly.
                    if e.contains("closed unexpectedly") {
                        self.invalidate_device(serial);
                    }
                    // Fall through to one-shot `shell_v2` / `exec:` once.
                }
            }
        }

        self.shell_v2(serial, command, timeout)
    }

    fn return_worker(&self, serial: &str, worker: PersistentWorker) {
        if let Ok(mut map) = self.workers.lock() {
            let queue = map.entry(serial.to_string()).or_default();
            if queue.len() < MAX_WORKERS_PER_SERIAL {
                queue.push_back(worker);
            }
        }
    }

    /// Run a shell command via ADB `shell,v2,raw:` with exact separated stdout, stderr, and exit_code.
    /// Automatically falls back to `exec:` on older Android devices without `shell,v2`.
    pub fn shell_v2(
        &self,
        serial: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<ShellOutput, String> {
        self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
        self.stats.shell_v2_calls.fetch_add(1, Ordering::Relaxed);

        let mut stream = self.connect(timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        select_transport(&mut stream, serial)?;

        let v2_service = format!("shell,v2,raw:{}", command);
        if adb_request(&mut stream, &v2_service).is_ok() {
            let mut stdout_bytes = Vec::new();
            let mut stderr_bytes = Vec::new();
            let mut exit_code = 0i32;
            let mut hdr = [0u8; 5];
            loop {
                match read_exact_or_eof(&mut stream, &mut hdr) {
                    Ok(false) => break,
                    Ok(true) => {}
                    Err(e) => return Err(format!("shell,v2 read error: {}", e)),
                }
                let packet_id = hdr[0];
                let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let mut payload = vec![0u8; len];
                if len > 0 {
                    stream
                        .read_exact(&mut payload)
                        .map_err(|e| format!("shell,v2 payload read error: {}", e))?;
                }
                match packet_id {
                    1 => stdout_bytes.extend_from_slice(&payload),
                    2 => stderr_bytes.extend_from_slice(&payload),
                    3 => {
                        if let Some(&code) = payload.first() {
                            exit_code = code as i32;
                        }
                        break;
                    }
                    _ => {}
                }
            }
            return Ok(ShellOutput {
                stdout: normalize_crlf(String::from_utf8_lossy(&stdout_bytes).into_owned()),
                stderr: normalize_crlf(String::from_utf8_lossy(&stderr_bytes).into_owned()),
                exit_code,
                via_persistent: false,
            });
        }

        // Legacy fallback: one-shot `exec:` (no PTY, merged output, exit code via sentinel).
        let mut stream2 = self.connect(timeout)?;
        let _ = stream2.set_read_timeout(Some(timeout));
        let _ = stream2.set_write_timeout(Some(timeout));
        select_transport(&mut stream2, serial)?;
        let seq = SENTINEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let token = format!("__PH_RC_{}__", seq);
        let wrapped = format!("exec:{} ; printf '\\n{}%d\\n' $?", command, token);
        adb_request(&mut stream2, &wrapped)?;
        let mut raw = Vec::new();
        stream2
            .read_to_end(&mut raw)
            .map_err(|e| format!("exec read failed: {}", e))?;
        let needle = format!("\n{}", token);
        let text = normalize_crlf(String::from_utf8_lossy(&raw).into_owned());
        if let Some(pos) = text.rfind(&needle) {
            let out = text[..pos].to_string();
            let rc = text[pos + needle.len()..]
                .trim()
                .parse::<i32>()
                .unwrap_or(0);
            Ok(ShellOutput {
                stdout: out,
                stderr: String::new(),
                exit_code: rc,
                via_persistent: false,
            })
        } else {
            Ok(ShellOutput {
                stdout: text,
                stderr: String::new(),
                exit_code: 0,
                via_persistent: false,
            })
        }
    }

    /// Run multiple shell commands in parallel across concurrent persistent TCP workers.
    pub fn shell_parallel(
        self: &Arc<Self>,
        serial: &str,
        commands: &[&str],
        timeout: Duration,
    ) -> Vec<Result<ShellOutput, String>> {
        if commands.is_empty() {
            return Vec::new();
        }
        if commands.len() == 1 {
            return vec![self.shell_fast(serial, commands[0], timeout)];
        }
        self.stats.parallel_batches.fetch_add(1, Ordering::Relaxed);
        std::thread::scope(|scope| {
            let handles: Vec<_> = commands
                .iter()
                .map(|&cmd| {
                    let client = Arc::clone(self);
                    let ser = serial.to_string();
                    scope.spawn(move || client.shell_fast(&ser, cmd, timeout))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err("parallel shell thread panicked".to_string()))
                })
                .collect()
        })
    }

    /// Execute a binary `exec:<command>` stream directly over TCP (e.g. `screencap -p`).
    /// Never corrupts binary data with CRLF translation.
    pub fn exec_bytes(
        &self,
        serial: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        select_transport(&mut stream, serial)?;
        adb_request(&mut stream, &format!("exec:{}", command))?;
        let mut out = Vec::with_capacity(256 * 1024);
        stream
            .read_to_end(&mut out)
            .map_err(|e| format!("exec stream read failed: {}", e))?;
        Ok(out)
    }

    /// Execute a host-level ADB command (e.g. `host:connect:...`, `host-serial:<s?>:forward:...`).
    pub fn host_command(&self, request: &str, timeout: Duration) -> Result<String, String> {
        self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        adb_request(&mut stream, request)?;
        read_adb_string_or_eof(&mut stream)
    }

    /// Execute a device-transport command returning a length-prefixed string (e.g. `reverse:list-forward`).
    pub fn device_command(
        &self,
        serial: &str,
        request: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        select_transport(&mut stream, serial)?;
        adb_request(&mut stream, request)?;
        read_adb_string_or_eof(&mut stream)
    }

    /// Native ADB `sync:STAT` (~3ms, zero process spawn).
    pub fn sync_stat(
        &self,
        serial: &str,
        remote_path: &str,
        timeout: Duration,
    ) -> Result<SyncEntry, String> {
        self.stats.sync_transfers.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.open_sync(serial, timeout)?;
        let path_bytes = remote_path.as_bytes();
        let mut req = Vec::with_capacity(8 + path_bytes.len());
        req.extend_from_slice(b"STAT");
        req.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
        req.extend_from_slice(path_bytes);
        stream
            .write_all(&req)
            .map_err(|e| format!("sync STAT write failed: {}", e))?;

        let mut resp = [0u8; 16];
        stream
            .read_exact(&mut resp)
            .map_err(|e| format!("sync STAT read failed: {}", e))?;
        let _ = stream.write_all(b"QUIT\0\0\0\0");
        if &resp[0..4] != b"STAT" {
            return Err(format!(
                "unexpected sync STAT response: {:?}",
                String::from_utf8_lossy(&resp[0..4])
            ));
        }
        let mode = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
        let size = u32::from_le_bytes([resp[8], resp[9], resp[10], resp[11]]);
        let mtime = u32::from_le_bytes([resp[12], resp[13], resp[14], resp[15]]);
        Ok(SyncEntry {
            name: remote_path.to_string(),
            mode,
            size,
            mtime,
        })
    }

    /// Native ADB `sync:LIST` (lists a remote directory without shell quoting).
    pub fn sync_list(
        &self,
        serial: &str,
        remote_dir: &str,
        timeout: Duration,
    ) -> Result<Vec<SyncEntry>, String> {
        self.stats.sync_transfers.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.open_sync(serial, timeout)?;
        let path_bytes = remote_dir.as_bytes();
        let mut req = Vec::with_capacity(8 + path_bytes.len());
        req.extend_from_slice(b"LIST");
        req.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
        req.extend_from_slice(path_bytes);
        stream
            .write_all(&req)
            .map_err(|e| format!("sync LIST write failed: {}", e))?;

        let mut entries = Vec::new();
        let mut hdr = [0u8; 20];
        loop {
            stream
                .read_exact(&mut hdr)
                .map_err(|e| format!("sync LIST read failed: {}", e))?;
            match &hdr[0..4] {
                b"DENT" => {
                    let mode = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                    let size = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                    let mtime = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
                    let namelen = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]) as usize;
                    let mut name_buf = vec![0u8; namelen];
                    if namelen > 0 {
                        stream
                            .read_exact(&mut name_buf)
                            .map_err(|e| format!("sync LIST name read failed: {}", e))?;
                    }
                    let name = String::from_utf8_lossy(&name_buf).into_owned();
                    if name != "." && name != ".." {
                        entries.push(SyncEntry {
                            name,
                            mode,
                            size,
                            mtime,
                        });
                    }
                }
                b"DONE" => break,
                b"FAIL" => {
                    let msg_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                    let mut msg = vec![0u8; msg_len];
                    let already = 12usize.min(msg_len);
                    msg[..already].copy_from_slice(&hdr[8..8 + already]);
                    if msg_len > already {
                        let _ = stream.read_exact(&mut msg[already..]);
                    }
                    return Err(format!(
                        "sync LIST failed: {}",
                        String::from_utf8_lossy(&msg)
                    ));
                }
                other => {
                    return Err(format!(
                        "unexpected sync LIST tag: {:?}",
                        String::from_utf8_lossy(other)
                    ));
                }
            }
        }
        let _ = stream.write_all(b"QUIT\0\0\0\0");
        Ok(entries)
    }

    /// Native ADB `sync:RECV` (pull remote file bytes directly over TCP).
    pub fn sync_pull_bytes(
        &self,
        serial: &str,
        remote_path: &str,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.stats.sync_transfers.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.open_sync(serial, timeout)?;
        let path_bytes = remote_path.as_bytes();
        let mut req = Vec::with_capacity(8 + path_bytes.len());
        req.extend_from_slice(b"RECV");
        req.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
        req.extend_from_slice(path_bytes);
        stream
            .write_all(&req)
            .map_err(|e| format!("sync RECV write failed: {}", e))?;

        let mut data = Vec::new();
        let mut hdr = [0u8; 8];
        loop {
            stream
                .read_exact(&mut hdr)
                .map_err(|e| format!("sync RECV header read failed: {}", e))?;
            let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
            match &hdr[0..4] {
                b"DATA" => {
                    let start = data.len();
                    data.resize(start + len, 0);
                    stream
                        .read_exact(&mut data[start..])
                        .map_err(|e| format!("sync RECV data read failed: {}", e))?;
                }
                b"DONE" => break,
                b"FAIL" => {
                    let mut msg = vec![0u8; len];
                    if len > 0 {
                        let _ = stream.read_exact(&mut msg);
                    }
                    return Err(format!(
                        "sync pull failed: {}",
                        String::from_utf8_lossy(&msg)
                    ));
                }
                other => {
                    return Err(format!(
                        "unexpected sync RECV tag: {:?}",
                        String::from_utf8_lossy(other)
                    ));
                }
            }
        }
        let _ = stream.write_all(b"QUIT\0\0\0\0");
        Ok(data)
    }

    /// Native ADB `sync:SEND` (push bytes directly to remote path over TCP).
    pub fn sync_push_bytes(
        &self,
        serial: &str,
        remote_path: &str,
        bytes: &[u8],
        mode: u32,
        timeout: Duration,
    ) -> Result<usize, String> {
        self.stats.sync_transfers.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.open_sync(serial, timeout)?;
        let spec = format!("{},{}", remote_path, mode);
        let spec_bytes = spec.as_bytes();
        let mut req = Vec::with_capacity(8 + spec_bytes.len());
        req.extend_from_slice(b"SEND");
        req.extend_from_slice(&(spec_bytes.len() as u32).to_le_bytes());
        req.extend_from_slice(spec_bytes);
        stream
            .write_all(&req)
            .map_err(|e| format!("sync SEND header write failed: {}", e))?;

        for chunk in bytes.chunks(SYNC_CHUNK_SIZE) {
            let mut hdr = [0u8; 8];
            hdr[0..4].copy_from_slice(b"DATA");
            hdr[4..8].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            stream
                .write_all(&hdr)
                .and_then(|_| stream.write_all(chunk))
                .map_err(|e| format!("sync SEND chunk write failed: {}", e))?;
        }

        let mtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let mut done = [0u8; 8];
        done[0..4].copy_from_slice(b"DONE");
        done[4..8].copy_from_slice(&mtime.to_le_bytes());
        stream
            .write_all(&done)
            .map_err(|e| format!("sync SEND DONE write failed: {}", e))?;

        let mut resp = [0u8; 8];
        stream
            .read_exact(&mut resp)
            .map_err(|e| format!("sync SEND response read failed: {}", e))?;
        let _ = stream.write_all(b"QUIT\0\0\0\0");
        match &resp[0..4] {
            b"OKAY" => Ok(bytes.len()),
            b"FAIL" => {
                let len = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]) as usize;
                let mut msg = vec![0u8; len];
                if len > 0 {
                    let _ = stream.read_exact(&mut msg);
                }
                Err(format!(
                    "sync push failed: {}",
                    String::from_utf8_lossy(&msg)
                ))
            }
            other => Err(format!(
                "unexpected sync SEND response: {:?}",
                String::from_utf8_lossy(other)
            )),
        }
    }

    fn open_sync(&self, serial: &str, timeout: Duration) -> Result<TcpStream, String> {
        self.stats.tcp_calls.fetch_add(1, Ordering::Relaxed);
        let mut stream = self.connect(timeout)?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        select_transport(&mut stream, serial)?;
        adb_request(&mut stream, "sync:")?;
        Ok(stream)
    }

    // ---- Per-device cache accessors -----------------------------------------

    pub fn get_cached_screen_state(&self, serial: &str) -> Option<(bool, bool)> {
        let guard = self.device_caches.lock().ok()?;
        let entry = guard.get(serial)?.screen_state?;
        if entry.captured_at.elapsed() < SCREEN_STATE_TTL {
            self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
            Some((entry.awake, entry.locked))
        } else {
            None
        }
    }

    pub fn put_cached_screen_state(&self, serial: &str, awake: bool, locked: bool) {
        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.device_caches.lock() {
            guard.entry(serial.to_string()).or_default().screen_state = Some(CachedScreenState {
                awake,
                locked,
                captured_at: Instant::now(),
            });
        }
    }

    pub fn invalidate_screen_state(&self, serial: &str) {
        if let Ok(mut guard) = self.device_caches.lock()
            && let Some(entry) = guard.get_mut(serial)
        {
            entry.screen_state = None;
        }
    }

    pub fn get_cached_display(&self, serial: &str) -> Option<(i32, i32, i32)> {
        let guard = self.device_caches.lock().ok()?;
        let d = guard.get(serial)?.display?;
        if d.captured_at.elapsed() < SCREEN_SIZE_TTL {
            self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
            Some((d.width, d.height, d.density))
        } else {
            None
        }
    }

    pub fn put_cached_display(&self, serial: &str, width: i32, height: i32, density: i32) {
        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.device_caches.lock() {
            guard.entry(serial.to_string()).or_default().display = Some(CachedDisplay {
                width,
                height,
                density,
                captured_at: Instant::now(),
            });
        }
    }

    pub fn invalidate_display(&self, serial: &str) {
        if let Ok(mut guard) = self.device_caches.lock()
            && let Some(entry) = guard.get_mut(serial)
        {
            entry.display = None;
        }
    }

    pub fn get_cached_props(&self, serial: &str) -> Option<CachedProps> {
        let guard = self.device_caches.lock().ok()?;
        let p = guard.get(serial)?.props.clone()?;
        self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
        Some(p)
    }

    pub fn put_cached_props(&self, serial: &str, props: CachedProps) {
        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.device_caches.lock() {
            guard.entry(serial.to_string()).or_default().props = Some(props);
        }
    }

    pub fn get_cached_packages(&self, serial: &str, include_system: bool) -> Option<Vec<String>> {
        let guard = self.device_caches.lock().ok()?;
        let cache = guard.get(serial)?;
        let slot = if include_system {
            &cache.packages_all
        } else {
            &cache.packages_third_party
        };
        let (list, ts) = slot.as_ref()?;
        if ts.elapsed() < PACKAGES_CACHE_TTL {
            self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
            Some(list.clone())
        } else {
            None
        }
    }

    pub fn put_cached_packages(&self, serial: &str, include_system: bool, packages: Vec<String>) {
        self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.device_caches.lock() {
            let entry = guard.entry(serial.to_string()).or_default();
            if include_system {
                entry.packages_all = Some((packages, Instant::now()));
            } else {
                entry.packages_third_party = Some((packages, Instant::now()));
            }
        }
    }

    pub fn invalidate_packages(&self, serial: &str) {
        if let Ok(mut guard) = self.device_caches.lock()
            && let Some(entry) = guard.get_mut(serial)
        {
            entry.packages_third_party = None;
            entry.packages_all = None;
        }
    }
}

impl Default for AdbClient {
    fn default() -> Self {
        Self::new()
    }
}

// ---- Low-level ADB wire helpers ---------------------------------------------

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let stream = if let Ok(ip) = host.parse() {
        let addr = SocketAddr::new(ip, port);
        TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("tcp connect {}:{} failed: {}", host, port, e))?
    } else {
        TcpStream::connect((host, port))
            .map_err(|e| format!("tcp connect {}:{} failed: {}", host, port, e))?
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    Ok(stream)
}

fn adb_request(stream: &mut TcpStream, cmd: &str) -> Result<(), String> {
    let bytes = cmd.as_bytes();
    if bytes.len() > 0xffff {
        return Err("ADB request exceeds 65535 bytes".to_string());
    }
    let header = format!("{:04x}", bytes.len());
    let mut packet = Vec::with_capacity(4 + bytes.len());
    packet.extend_from_slice(header.as_bytes());
    packet.extend_from_slice(bytes);
    stream
        .write_all(&packet)
        .map_err(|e| format!("ADB write failed: {}", e))?;

    let mut status = [0u8; 4];
    stream
        .read_exact(&mut status)
        .map_err(|e| format!("ADB status read failed: {}", e))?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let msg = read_adb_string(stream).unwrap_or_else(|_| "unknown ADB failure".to_string());
            Err(msg)
        }
        other => Err(format!(
            "unexpected ADB protocol status: {:?}",
            String::from_utf8_lossy(other)
        )),
    }
}

fn select_transport(stream: &mut TcpStream, serial: &str) -> Result<(), String> {
    if serial.is_empty() {
        adb_request(stream, "host:transport-any")
    } else {
        adb_request(stream, &format!("host:transport:{}", serial))
    }
}

fn read_adb_string(stream: &mut TcpStream) -> Result<String, String> {
    let mut len_hex = [0u8; 4];
    stream
        .read_exact(&mut len_hex)
        .map_err(|e| format!("ADB length read failed: {}", e))?;
    let len_str = std::str::from_utf8(&len_hex)
        .map_err(|_| "invalid UTF-8 in ADB length header".to_string())?;
    let len = usize::from_str_radix(len_str, 16)
        .map_err(|_| format!("invalid hex ADB length '{}'", len_str))?;
    let mut body = vec![0u8; len];
    if len > 0 {
        stream
            .read_exact(&mut body)
            .map_err(|e| format!("ADB body read failed: {}", e))?;
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Some ADB host commands (like `forward:` add/remove) return `OKAY` with no length-prefixed body,
/// whereas others (`list-forward`, `host:connect:...`) return a 4-hex-digit length + payload.
fn read_adb_string_or_eof(stream: &mut TcpStream) -> Result<String, String> {
    let mut len_hex = [0u8; 4];
    match read_exact_or_eof(stream, &mut len_hex)? {
        false => Ok(String::new()),
        true => {
            if let Ok(len_str) = std::str::from_utf8(&len_hex)
                && let Ok(len) = usize::from_str_radix(len_str, 16)
            {
                let mut body = vec![0u8; len];
                if len > 0 {
                    stream
                        .read_exact(&mut body)
                        .map_err(|e| format!("ADB body read failed: {}", e))?;
                }
                return Ok(String::from_utf8_lossy(&body).into_owned());
            }
            // Fallback: read remaining bytes verbatim.
            let mut rest = len_hex.to_vec();
            let _ = stream.read_to_end(&mut rest);
            Ok(String::from_utf8_lossy(&rest).into_owned())
        }
    }
}

fn read_exact_or_eof(stream: &mut TcpStream, buf: &mut [u8]) -> Result<bool, String> {
    let mut read_total = 0usize;
    while read_total < buf.len() {
        match stream.read(&mut buf[read_total..]) {
            Ok(0) => {
                if read_total == 0 {
                    return Ok(false);
                }
                return Err("unexpected EOF mid-header".to_string());
            }
            Ok(n) => read_total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(true)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn normalize_crlf(s: String) -> String {
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s
    }
}

pub fn parse_devices_l(text: &str) -> Vec<ConnectedDevice> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("List of devices") {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        let details = parts.collect::<Vec<_>>().join(" ");
        let is_usb = !serial.contains(':') || details.contains("usb:");
        devices.push(ConnectedDevice {
            serial: serial.to_string(),
            state: state.to_string(),
            details,
            is_usb,
        });
    }
    devices
}

fn pick_best_device(online: &[&ConnectedDevice]) -> String {
    if online.len() == 1 {
        return online[0].serial.clone();
    }
    let usb: Vec<&&ConnectedDevice> = online.iter().filter(|d| d.is_usb).collect();
    if usb.len() == 1 {
        return usb[0].serial.clone();
    }
    online[0].serial.clone()
}
