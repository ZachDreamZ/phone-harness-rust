//! Structured Android system parsers & resolvers driven by real OpenCode session workflows:
//! - Notifications (`dumpsys notification --noredact`) with auto-extracted OTP codes & amounts
//! - Multi-line-safe `content query` parser (SMS, Call Log, Contacts, Settings, custom URIs)
//! - Rich device telemetry (`parse_device_info`)
//! - Package inspector (`parse_app_info`) & fuzzy app-name resolver
//! - Active media session parser (`dumpsys media_session`)
//! - Expanded 45+ Android keycode table & key combo mapping
//! - Fast `dumpsys window policy` screen-state parser

use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

/// Expanded keycode lookup (45+ Android keycodes + raw numeric keycode passthrough).
pub fn key_code(name: &str) -> Option<i32> {
    let upper = name.trim().to_ascii_uppercase();
    let trimmed = upper.strip_prefix("KEYCODE_").unwrap_or(&upper);
    match trimmed {
        "HOME" => Some(3),
        "BACK" => Some(4),
        "CALL" => Some(5),
        "ENDCALL" => Some(6),
        "DPAD_UP" | "UP" => Some(19),
        "DPAD_DOWN" | "DOWN" => Some(20),
        "DPAD_LEFT" | "LEFT" => Some(21),
        "DPAD_RIGHT" | "RIGHT" => Some(22),
        "DPAD_CENTER" | "OK" => Some(23),
        "VOLUME_UP" => Some(24),
        "VOLUME_DOWN" => Some(25),
        "POWER" => Some(26),
        "CAMERA" => Some(27),
        "CLEAR" => Some(28),
        "TAB" => Some(61),
        "SPACE" => Some(62),
        "ENTER" | "RETURN" => Some(66),
        "DELETE" | "DEL" | "BACKSPACE" => Some(67),
        "HEADSET_HOOK" | "HEADSETHOOK" => Some(79),
        "MENU" => Some(82),
        "NOTIFICATION" => Some(83),
        "SEARCH" => Some(84),
        "MEDIA_PLAY_PAUSE" | "PLAY_PAUSE" => Some(85),
        "MEDIA_STOP" => Some(86),
        "MEDIA_NEXT" | "NEXT" => Some(87),
        "MEDIA_PREVIOUS" | "PREVIOUS" | "PREV" => Some(88),
        "MEDIA_REWIND" => Some(89),
        "MEDIA_FAST_FORWARD" => Some(90),
        "MUTE" => Some(91),
        "PAGE_UP" => Some(92),
        "PAGE_DOWN" => Some(93),
        "ESCAPE" | "ESC" => Some(111),
        "FORWARD_DEL" => Some(112),
        "CTRL_LEFT" | "CTRL" => Some(113),
        "CTRL_RIGHT" => Some(114),
        "ALT_LEFT" | "ALT" => Some(57),
        "ALT_RIGHT" => Some(58),
        "SHIFT_LEFT" | "SHIFT" => Some(59),
        "SHIFT_RIGHT" => Some(60),
        "MOVE_HOME" => Some(122),
        "MOVE_END" => Some(123),
        "INSERT" => Some(124),
        "MEDIA_PLAY" => Some(126),
        "MEDIA_PAUSE" => Some(127),
        "VOLUME_MUTE" => Some(164),
        "APP_SWITCH" | "RECENTS" | "OVERVIEW" => Some(187),
        "RECORD" => Some(208),
        "BRIGHTNESS_DOWN" => Some(220),
        "BRIGHTNESS_UP" => Some(221),
        "SLEEP" => Some(223),
        "WAKEUP" | "WAKE" => Some(224),
        "CUT" => Some(277),
        "COPY" => Some(278),
        "PASTE" => Some(279),
        "A" => Some(29),
        "C" => Some(31),
        "V" => Some(50),
        "X" => Some(52),
        "Z" => Some(54),
        _ => {
            if let Ok(code) = trimmed.parse::<i32>()
                && (0..=350).contains(&code)
            {
                return Some(code);
            }
            None
        }
    }
}

/// Fast screen awake/locked detection from `dumpsys window policy` (~76ms vs ~500ms power+window).
/// Returns `(awake, locked)` if confident signals exist, or `None` to fall back to power+window.
pub fn parse_window_policy_state(policy: &str) -> Option<(bool, bool)> {
    let mut awake: Option<bool> = None;
    let mut locked: Option<bool> = None;

    for raw in policy.lines() {
        let line = raw.trim();
        if line.contains("interactiveState=INTERACTIVE_STATE_AWAKE")
            || line.contains("screenState=SCREEN_STATE_ON")
        {
            awake = Some(true);
        } else if line.contains("interactiveState=INTERACTIVE_STATE_SLEEPING")
            || line.contains("interactiveState=INTERACTIVE_STATE_ASLEEP")
            || line.contains("screenState=SCREEN_STATE_OFF")
        {
            awake = Some(false);
        }

        // KeyguardServiceDelegate / KeyguardStateMonitor exact flags (ignore stale showingAndNotOccluded).
        if let Some(v) = exact_kv_bool(line, "mIsShowing")
            .or_else(|| exact_kv_bool(line, "showing"))
            .or_else(|| exact_kv_bool(line, "mShowingLockscreen"))
            .or_else(|| exact_kv_bool(line, "isStatusBarKeyguard"))
        {
            locked = Some(v);
        }
    }

    match (awake, locked) {
        (Some(a), Some(l)) => Some((a, l)),
        (Some(a), None) => Some((a, false)),
        _ => None,
    }
}

fn exact_kv_bool(line: &str, key: &str) -> Option<bool> {
    let rest = line.strip_prefix(key)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Parse `mInputShown=true/false` from `dumpsys input_method`.
pub fn parse_keyboard_visible(input_method_dump: &str) -> bool {
    input_method_dump.contains("mInputShown=true")
}

/// Extract 4–8 digit OTP / verification codes from notification or SMS text.
pub fn extract_otp_codes(text: &str) -> Vec<String> {
    static OTP_RE: OnceLock<Regex> = OnceLock::new();
    let re = OTP_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:code|otp|pin|passcode|verification|verify|token|tac|mpin)[^0-9]{0,20}(\d{4,8})\b|\b(\d{6})\b").unwrap()
    });
    let mut codes = Vec::new();
    for cap in re.captures_iter(text) {
        let code = cap
            .get(1)
            .or_else(|| cap.get(2))
            .map(|m| m.as_str().to_string());
        if let Some(c) = code
            && !codes.contains(&c)
        {
            codes.push(c);
        }
    }
    codes
}

/// Extract currency amounts (PHP/₱, USD/$, EUR/€, GBP/£, USDT) from alerts/notifications.
pub fn extract_amounts(text: &str) -> Vec<String> {
    static AMT_RE: OnceLock<Regex> = OnceLock::new();
    let re = AMT_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:PHP|USD|EUR|GBP|USDT|₱|\$|€|£)\s*[0-9]{1,3}(?:,[0-9]{3})*(?:\.[0-9]{1,2})?|(?:PHP|USD|EUR|GBP|USDT|₱|\$|€|£)\s*[0-9]+(?:\.[0-9]{1,2})?").unwrap()
    });
    let mut out = Vec::new();
    for m in re.find_iter(text) {
        let s = m.as_str().trim().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Parse `dumpsys notification --noredact` into structured notification records.
pub fn parse_notifications(
    dump: &str,
    package_filter: Option<&str>,
    text_filter: Option<&str>,
    include_ongoing: bool,
    limit: usize,
) -> Vec<Value> {
    static REC_RE: OnceLock<Regex> = OnceLock::new();
    let rec_re = REC_RE.get_or_init(|| {
        Regex::new(r"NotificationRecord\([^)]*pkg=([^\s)]+)[^)]*key=([^\s)]+)").unwrap()
    });
    static EXTRA_RE: OnceLock<Regex> = OnceLock::new();
    let extra_re = EXTRA_RE.get_or_init(|| {
        Regex::new(r"android\.(title|text|subText|bigText|infoText)=String\s*\((.*)\)\s*$").unwrap()
    });

    let pkg_needle = package_filter.map(|s| s.to_lowercase());
    let txt_needle = text_filter.map(|s| s.to_lowercase());
    let cap = if limit == 0 { 30 } else { limit.min(200) };

    struct Rec {
        package: String,
        key: String,
        title: String,
        text: String,
        sub_text: String,
        big_text: String,
        ticker: String,
        channel: String,
        post_time: String,
        ongoing: bool,
        clearable: bool,
    }

    let mut records: Vec<Rec> = Vec::new();
    let mut current: Option<Rec> = None;

    for raw in dump.lines() {
        let line = raw.trim();
        if line.starts_with("NotificationRecord(") {
            if let Some(rec) = current.take() {
                records.push(rec);
            }
            if let Some(cap) = rec_re.captures(line) {
                current = Some(Rec {
                    package: cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string(),
                    key: cap.get(2).map(|m| m.as_str()).unwrap_or("").to_string(),
                    title: String::new(),
                    text: String::new(),
                    sub_text: String::new(),
                    big_text: String::new(),
                    ticker: String::new(),
                    channel: String::new(),
                    post_time: String::new(),
                    ongoing: false,
                    clearable: true,
                });
            }
            continue;
        }
        // Stop before historical/archived sections so active shade notifications come first.
        if line.starts_with("Stats:")
            || line.starts_with("Zen Mode:")
            || line.starts_with("Snoozed notifications:")
        {
            if let Some(rec) = current.take() {
                records.push(rec);
            }
            break;
        }
        let Some(rec) = current.as_mut() else {
            continue;
        };
        if let Some(cap) = extra_re.captures(line) {
            let field = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let val = cap
                .get(2)
                .map(|m| m.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            match field {
                "title" => rec.title = val,
                "text" => rec.text = val,
                "subText" => rec.sub_text = val,
                "bigText" => rec.big_text = val,
                _ => {}
            }
        } else if let Some(rest) = line.strip_prefix("tickerText=") {
            if rest != "null" && !rest.is_empty() {
                rec.ticker = rest.to_string();
            }
        } else if let Some(rest) = line.strip_prefix("channel=") {
            rec.channel = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("postTime=") {
            rec.post_time = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if line.contains("FLAG_ONGOING_EVENT") || line.contains("isOngoing=true") {
            rec.ongoing = true;
            rec.clearable = false;
        } else if line.contains("FLAG_NO_CLEAR") {
            rec.clearable = false;
        }
    }
    if let Some(rec) = current.take() {
        records.push(rec);
    }

    let mut out = Vec::new();
    for rec in records {
        if !include_ongoing && rec.ongoing {
            continue;
        }
        if let Some(ref p) = pkg_needle
            && !rec.package.to_lowercase().contains(p)
        {
            continue;
        }
        let body = if !rec.big_text.is_empty() {
            &rec.big_text
        } else if !rec.text.is_empty() {
            &rec.text
        } else {
            &rec.ticker
        };
        let combined = format!("{} {} {} {}", rec.title, rec.text, rec.big_text, rec.ticker);
        if let Some(ref t) = txt_needle
            && !combined.to_lowercase().contains(t)
        {
            continue;
        }
        if rec.title.is_empty() && body.is_empty() && pkg_needle.is_none() {
            continue;
        }
        let codes = extract_otp_codes(&combined);
        let amounts = extract_amounts(&combined);
        out.push(json!({
            "package": rec.package,
            "key": rec.key,
            "title": rec.title,
            "text": rec.text,
            "big_text": rec.big_text,
            "sub_text": rec.sub_text,
            "ticker": rec.ticker,
            "channel": rec.channel,
            "post_time": rec.post_time,
            "ongoing": rec.ongoing,
            "clearable": rec.clearable,
            "extracted_codes": codes,
            "extracted_amounts": amounts,
        }));
        if out.len() >= cap {
            break;
        }
    }
    out
}

/// Multi-line-safe Android `content query` row parser.
/// Handles bodies containing commas and embedded newlines cleanly by scanning known `key=` boundaries.
pub fn parse_content_query(
    output: &str,
    known_keys: &[&str],
    limit: usize,
) -> Vec<Map<String, Value>> {
    let mut raw_rows: Vec<String> = Vec::new();
    for line in output.lines() {
        if line.starts_with("Row: ") {
            raw_rows.push(line.to_string());
        } else if let Some(last) = raw_rows.last_mut() {
            last.push('\n');
            last.push_str(line);
        }
    }

    let cap = if limit == 0 { 50 } else { limit.min(5000) };
    let mut rows = Vec::new();
    for raw in raw_rows.into_iter().take(cap) {
        // Strip leading `Row: <N> `
        let Some(after_prefix) = raw.strip_prefix("Row: ") else {
            continue;
        };
        let body = match after_prefix.find(' ') {
            Some(sp) => &after_prefix[sp + 1..],
            None => continue,
        };
        let parsed = if !known_keys.is_empty() {
            parse_row_with_keys(body, known_keys)
        } else {
            parse_row_generic(body)
        };
        if !parsed.is_empty() {
            rows.push(parsed);
        }
    }
    rows
}

fn parse_row_with_keys(body: &str, keys: &[&str]) -> Map<String, Value> {
    let mut positions: Vec<(usize, &str, usize)> = Vec::new();
    for &k in keys {
        let needle_start = format!("{}=", k);
        let needle_mid = format!(", {}=", k);
        if body.starts_with(&needle_start) {
            positions.push((0, k, needle_start.len()));
        } else if let Some(idx) = body.find(&needle_mid) {
            positions.push((idx, k, idx + needle_mid.len()));
        }
    }
    positions.sort_by_key(|p| p.0);
    let mut map = Map::new();
    for i in 0..positions.len() {
        let (_, key, val_start) = positions[i];
        let val_end = if i + 1 < positions.len() {
            positions[i + 1].0
        } else {
            body.len()
        };
        let val = body[val_start..val_end].trim();
        map.insert(key.to_string(), Value::String(val.to_string()));
    }
    map
}

fn parse_row_generic(body: &str) -> Map<String, Value> {
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    let re = KEY_RE.get_or_init(|| Regex::new(r"(?:^|, )([a-zA-Z0-9_.\-]+)=").unwrap());
    let mut spans: Vec<(usize, String, usize)> = Vec::new();
    for cap in re.captures_iter(body) {
        let full = cap.get(0).unwrap();
        let k = cap.get(1).unwrap().as_str().to_string();
        spans.push((full.start(), k, full.end()));
    }
    let mut map = Map::new();
    for i in 0..spans.len() {
        let (_, ref key, val_start) = spans[i];
        let val_end = if i + 1 < spans.len() {
            spans[i + 1].0
        } else {
            body.len()
        };
        let val = body[val_start..val_end].trim();
        map.insert(key.clone(), Value::String(val.to_string()));
    }
    map
}

/// Resolve a human-friendly app name or partial package to a concrete installed Android package.
/// Returns `(resolved_package, suggestions)` where `suggestions` holds close matches if unresolved.
pub fn resolve_app_package(
    input: &str,
    installed_packages: &[String],
) -> (Option<String>, Vec<String>) {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return (None, Vec::new());
    }
    let lower = trimmed.to_ascii_lowercase();

    // 1. Exact installed match (case-insensitive).
    if let Some(exact) = installed_packages
        .iter()
        .find(|p| p.eq_ignore_ascii_case(trimmed))
    {
        return (Some(exact.clone()), Vec::new());
    }

    // 2. Expanded built-in alias table (50+ common apps, prioritizing installed variants).
    let alias_candidates: &[&str] = match lower.as_str() {
        "chrome" | "browser" => &["com.android.chrome", "com.chrome.beta"],
        "settings" => &["com.android.settings"],
        "youtube" => &["com.google.android.youtube", "app.revanced.android.youtube"],
        "gmail" | "mail" => &["com.google.android.gm"],
        "maps" | "google maps" => &["com.google.android.apps.maps"],
        "camera" => &[
            "com.huawei.camera",
            "com.android.camera",
            "com.google.android.GoogleCamera",
        ],
        "gallery" | "photos" => &["com.android.gallery3d", "com.google.android.apps.photos"],
        "play store" | "playstore" | "play" => &["com.android.vending"],
        "messages" | "sms" => &["com.google.android.apps.messaging", "com.android.mms"],
        "phone" | "dialer" => &[
            "com.google.android.dialer",
            "com.android.contacts",
            "com.android.dialer",
        ],
        "contacts" => &["com.google.android.contacts", "com.android.contacts"],
        "clock" | "alarm" => &["com.google.android.deskclock", "com.android.deskclock"],
        "calculator" | "calc" => &[
            "com.google.android.calculator",
            "com.android.calculator2",
            "com.huawei.calculator",
        ],
        "calendar" => &["com.google.android.calendar", "com.android.calendar"],
        "files" | "file manager" => &[
            "com.google.android.apps.nbu.files",
            "com.huawei.filemanager",
            "com.android.documentsui",
        ],
        "whatsapp" => &["com.whatsapp", "com.whatsapp.w4b"],
        "telegram" => &[
            "org.telegram.messenger",
            "org.telegram.messenger.web",
            "org.thunderdog.challegram",
        ],
        "instagram" | "ig" => &["com.instagram.android"],
        "tiktok" => &["com.ss.android.ugc.trill", "com.zhiliaoapp.musically"],
        "facebook" | "fb" => &["com.facebook.katana", "com.facebook.lite"],
        "messenger" => &["com.facebook.orca", "com.facebook.mlite"],
        "twitter" | "x" => &["com.twitter.android"],
        "discord" => &["com.discord"],
        "spotify" => &["com.spotify.music"],
        "reddit" => &["com.reddit.frontpage"],
        "netflix" => &["com.netflix.mediaclient"],
        "twitch" => &["tv.twitch.android.app"],
        "steam" => &["com.valvesoftware.android.steam.community"],
        "tailscale" => &["com.tailscale.ipn"],
        "termux" => &["com.termux"],
        "chatgpt" => &["com.openai.chatgpt"],
        "claude" => &["com.anthropic.claude"],
        "gemini" => &["com.google.android.apps.bard"],
        "gcash" => &["com.globe.gcash.android"],
        "maya" | "paymaya" => &["com.paymaya"],
        "seabank" | "maribank" => &["ph.seabank.seabank", "com.maribank.ph"],
        "shopee" => &["com.shopee.ph", "com.shopee.app"],
        "lazada" => &["com.lazada.android"],
        "grab" => &["com.grabtaxi.passenger"],
        "okx" => &["com.okinc.okex.gp", "com.okinc.okex"],
        "binance" => &["com.binance.dev"],
        "gauth" | "authenticator" => &["com.google.android.apps.authenticator2"],
        "xianstream" => &["app.xianstream", "com.xianstream"],
        _ => &[],
    };
    for &cand in alias_candidates {
        if installed_packages.is_empty()
            || installed_packages
                .iter()
                .any(|p| p.eq_ignore_ascii_case(cand))
        {
            return (Some(cand.to_string()), Vec::new());
        }
    }

    // 3. Fuzzy match over installed package names (split tokens & substring).
    if !installed_packages.is_empty() {
        let compact_query: String = lower
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let mut scored: Vec<(i32, &String)> = Vec::new();
        for pkg in installed_packages {
            let pl = pkg.to_ascii_lowercase();
            let segments: Vec<&str> = pl.split('.').collect();
            let mut score = 0i32;
            if segments.iter().any(|&seg| seg == compact_query) {
                score += 100;
            } else if segments
                .last()
                .map(|s| s.contains(&compact_query))
                .unwrap_or(false)
            {
                score += 75;
            } else if pl.contains(&compact_query) {
                score += 50;
            }
            if score > 0 {
                // Prefer shorter, more specific package names on tie.
                score -= (pkg.len() as i32) / 10;
                scored.push((score, pkg));
            }
        }
        scored.sort_by_key(|b| std::cmp::Reverse(b.0));
        if let Some(&(best_score, best_pkg)) = scored.first() {
            if best_score >= 45 {
                let suggestions = scored.iter().take(5).map(|(_, p)| (*p).clone()).collect();
                return (Some(best_pkg.clone()), suggestions);
            }
            let suggestions = scored.iter().take(5).map(|(_, p)| (*p).clone()).collect();
            return (None, suggestions);
        }
    }

    // 4. If it looks like a package name already (`a.b`), let caller attempt it directly.
    if trimmed.contains('.') && !trimmed.contains(' ') {
        return (Some(trimmed.to_string()), Vec::new());
    }
    (None, Vec::new())
}

/// Parse combined parallel snapshot into rich structured `phone_device_info` JSON.
pub fn parse_device_info(
    props_out: &str,
    battery_out: &str,
    mem_out: &str,
    df_out: &str,
    wifi_out: &str,
    display_out: &str,
    uptime_out: &str,
) -> Value {
    let prop_lines: Vec<&str> = props_out.lines().map(str::trim).collect();
    let prop = |idx: usize| prop_lines.get(idx).copied().unwrap_or("").to_string();

    // Battery
    let mut bat_level: Option<i32> = None;
    let mut bat_temp_c: Option<f64> = None;
    let mut bat_status = String::new();
    let mut bat_plugged = false;
    for line in battery_out.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("level:") {
            bat_level = v.trim().parse().ok();
        } else if let Some(v) = t.strip_prefix("temperature:") {
            bat_temp_c = v.trim().parse::<f64>().ok().map(|n| n.round() / 10.0);
        } else if let Some(v) = t.strip_prefix("status:") {
            bat_status = match v.trim() {
                "2" => "charging",
                "3" => "discharging",
                "4" => "not_charging",
                "5" => "full",
                other => other,
            }
            .to_string();
        } else if t.starts_with("AC powered: true")
            || t.starts_with("USB powered: true")
            || t.starts_with("Wireless powered: true")
        {
            bat_plugged = true;
        }
    }

    // Memory (/proc/meminfo)
    let mut mem_total_kb = 0u64;
    let mut mem_avail_kb = 0u64;
    for line in mem_out.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            mem_total_kb = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            mem_avail_kb = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
    }

    // Storage (`df -k /data`)
    let mut storage_total_mb = 0u64;
    let mut storage_avail_mb = 0u64;
    let mut storage_used_pct = String::new();
    for line in df_out.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 {
            storage_total_mb = cols[1].parse::<u64>().unwrap_or(0) / 1024;
            storage_avail_mb = cols[3].parse::<u64>().unwrap_or(0) / 1024;
            storage_used_pct = cols[4].to_string();
            break;
        }
    }

    // Wi-Fi IP & SSID
    let mut ip_addr = String::new();
    let mut ssid = String::new();
    static IP_RE: OnceLock<Regex> = OnceLock::new();
    let ip_re = IP_RE.get_or_init(|| Regex::new(r"inet\s+(\d+\.\d+\.\d+\.\d+)").unwrap());
    if let Some(cap) = ip_re.captures(wifi_out) {
        ip_addr = cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
    }
    static SSID_RE: OnceLock<Regex> = OnceLock::new();
    let ssid_re = SSID_RE.get_or_init(|| Regex::new(r#"SSID:\s*"?([^",\r\n]+)"?"#).unwrap());
    if let Some(cap) = ssid_re.captures(wifi_out) {
        let s = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        if s != "<unknown ssid>" {
            ssid = s.to_string();
        }
    }

    // Display size & density
    static SIZE_RE: OnceLock<Regex> = OnceLock::new();
    let size_re = SIZE_RE.get_or_init(|| Regex::new(r"(\d+)x(\d+)").unwrap());
    let (width, height) = size_re
        .captures(display_out)
        .map(|c| {
            (
                c[1].parse::<i32>().unwrap_or(0),
                c[2].parse::<i32>().unwrap_or(0),
            )
        })
        .unwrap_or((0, 0));
    static DENS_RE: OnceLock<Regex> = OnceLock::new();
    let dens_re = DENS_RE.get_or_init(|| Regex::new(r"density:\s*(\d+)").unwrap());
    let density = dens_re
        .captures(display_out)
        .and_then(|c| c[1].parse::<i32>().ok())
        .unwrap_or(0);

    let uptime_secs = uptime_out
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    json!({
        "model": prop(0),
        "manufacturer": prop(1),
        "android_version": prop(2),
        "sdk_int": prop(3).parse::<i32>().unwrap_or(0),
        "abi": prop(4),
        "security_patch": prop(5),
        "sim_operator": prop(6),
        "display": {
            "width": width,
            "height": height,
            "density_dpi": density,
        },
        "battery": {
            "level": bat_level,
            "temperature_c": bat_temp_c,
            "status": bat_status,
            "plugged": bat_plugged,
        },
        "memory": {
            "total_mb": mem_total_kb / 1024,
            "available_mb": mem_avail_kb / 1024,
            "used_mb": mem_total_kb.saturating_sub(mem_avail_kb) / 1024,
        },
        "storage_data": {
            "total_mb": storage_total_mb,
            "available_mb": storage_avail_mb,
            "used_pct": storage_used_pct,
        },
        "network": {
            "wifi_ip": ip_addr,
            "wifi_ssid": ssid,
        },
        "uptime_seconds": uptime_secs.round() as u64,
    })
}

/// Parse `dumpsys package <pkg>` + `pidof` + `resolve-activity` into structured app info.
pub fn parse_app_info(
    package: &str,
    dumpsys_pkg: &str,
    pidof_out: &str,
    launcher_out: &str,
) -> Value {
    let installed =
        !dumpsys_pkg.trim().is_empty() && !dumpsys_pkg.contains("Unable to find package");
    let pids: Vec<i32> = pidof_out
        .split_whitespace()
        .filter_map(|s| s.parse::<i32>().ok())
        .collect();

    let mut version_name = String::new();
    let mut version_code = String::new();
    let mut uid = String::new();
    let mut apk_path = String::new();
    let mut first_install = String::new();
    let mut last_update = String::new();
    let mut granted_permissions = Vec::new();
    let mut in_runtime_perms = false;

    for raw in dumpsys_pkg.lines() {
        let line = raw.trim();
        if let Some(v) = line.strip_prefix("versionName=") {
            version_name = v.to_string();
        } else if let Some(v) = line.strip_prefix("versionCode=") {
            version_code = v.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(v) = line.strip_prefix("userId=") {
            uid = v.to_string();
        } else if let Some(v) = line.strip_prefix("codePath=") {
            apk_path = v.to_string();
        } else if let Some(v) = line.strip_prefix("firstInstallTime=") {
            first_install = v.to_string();
        } else if let Some(v) = line.strip_prefix("lastUpdateTime=") {
            last_update = v.to_string();
        } else if line.starts_with("runtime permissions:")
            || line.starts_with("install permissions:")
        {
            in_runtime_perms = true;
        } else if in_runtime_perms
            && line.contains(": granted=true")
            && let Some((perm, _)) = line.split_once(':')
        {
            granted_permissions.push(perm.trim().to_string());
        } else if in_runtime_perms && !line.contains("granted=") && !line.is_empty() {
            in_runtime_perms = false;
        }
    }

    let launcher_activity = launcher_out
        .lines()
        .map(str::trim)
        .rev()
        .find(|l| l.contains('/') && !l.starts_with("priority=") && !l.contains(' '))
        .unwrap_or("")
        .to_string();

    json!({
        "package": package,
        "installed": installed,
        "running": !pids.is_empty(),
        "pids": pids,
        "version_name": version_name,
        "version_code": version_code,
        "uid": uid,
        "launcher_activity": launcher_activity,
        "apk_path": apk_path,
        "first_install_time": first_install,
        "last_update_time": last_update,
        "granted_permissions_count": granted_permissions.len(),
        "granted_permissions": granted_permissions,
    })
}

/// Parse `dumpsys media_session` to report active audio/video playback state and metadata.
pub fn parse_media_sessions(dump: &str) -> Vec<Value> {
    let mut sessions = Vec::new();
    let mut cur_pkg = String::new();
    let mut cur_active = false;
    let mut cur_state = String::new();
    let mut cur_meta = String::new();

    let flush = |sessions: &mut Vec<Value>,
                 pkg: &mut String,
                 active: &mut bool,
                 state: &mut String,
                 meta: &mut String| {
        if !pkg.is_empty() && (*active || !state.is_empty() || !meta.is_empty()) {
            sessions.push(json!({
                "package": pkg.clone(),
                "active": *active,
                "playback_state": state.clone(),
                "metadata": meta.clone(),
            }));
        }
        pkg.clear();
        *active = false;
        state.clear();
        meta.clear();
    };

    for raw in dump.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("package=") {
            flush(
                &mut sessions,
                &mut cur_pkg,
                &mut cur_active,
                &mut cur_state,
                &mut cur_meta,
            );
            cur_pkg = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if line.contains("active=true") {
            cur_active = true;
        } else if let Some(rest) = line.strip_prefix("state=PlaybackState") {
            if rest.contains("state=3") || rest.contains("PLAYING") {
                cur_state = "playing".to_string();
            } else if rest.contains("state=2") || rest.contains("PAUSED") {
                cur_state = "paused".to_string();
            } else if rest.contains("state=1") || rest.contains("STOPPED") {
                cur_state = "stopped".to_string();
            } else if rest.contains("state=6") || rest.contains("BUFFERING") {
                cur_state = "buffering".to_string();
            } else {
                cur_state = rest.chars().take(80).collect();
            }
        } else if let Some(rest) = line.strip_prefix("metadata:") {
            cur_meta = rest.trim().to_string();
        }
    }
    flush(
        &mut sessions,
        &mut cur_pkg,
        &mut cur_active,
        &mut cur_state,
        &mut cur_meta,
    );
    sessions
}
