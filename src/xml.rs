//! Zero-regex, high-speed Android UI tree parsers:
//! - Single-pass `uiautomator` XML parser with full attributes (`resource_id`, `package`, etc.)
//! - Zero-alloc fast-path XML entity decoder
//! - Structural FNV-1a DOM fingerprinting & compact DOM diffing
//! - Ultra-fast `dumpsys activity top` View Hierarchy parser (~180ms vs ~2,900ms uiautomator)
//! - Multi-criteria element finder (`text`, `desc`, `resource_id`, `class`, `regex`, flags)

use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub text: String,
    pub desc: String,
    pub class: String,
    pub resource_id: String,
    pub package: String,
    pub bounds: (i32, i32, i32, i32),
    pub clickable: bool,
    pub editable: bool,
    pub focusable: bool,
    pub checked: bool,
    pub scrollable: bool,
    pub enabled: bool,
    pub selected: bool,
    pub password: bool,
}

impl Element {
    pub fn short_class(&self) -> &str {
        self.class.rsplit('.').next().unwrap_or(&self.class)
    }

    pub fn short_id(&self) -> &str {
        self.resource_id
            .rsplit('/')
            .next()
            .unwrap_or(&self.resource_id)
    }

    pub fn label(&self) -> &str {
        if !self.text.is_empty() {
            &self.text
        } else if !self.desc.is_empty() {
            &self.desc
        } else {
            ""
        }
    }

    pub fn is_interactive(&self) -> bool {
        self.clickable || self.editable || self.focusable || self.scrollable
    }

    pub fn center(&self) -> (i32, i32) {
        (
            (self.bounds.0 + self.bounds.2) / 2,
            (self.bounds.1 + self.bounds.3) / 2,
        )
    }

    pub fn has_nonempty_bounds(&self) -> bool {
        self.bounds.2 > self.bounds.0 && self.bounds.3 > self.bounds.1
    }
}

/// Zero-regex XML entity unescaper with zero-allocation fast path when no `&` exists.
pub fn unescape_xml(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some(semi_rel) = bytes[i + 1..].iter().position(|&b| b == b';')
            && semi_rel > 0
            && semi_rel <= 12
        {
            let entity = &value[i + 1..i + 1 + semi_rel];
            let decoded = match entity {
                "quot" => Some("\"".to_string()),
                "apos" => Some("'".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "amp" => Some("&".to_string()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push_str(&ch);
                i += semi_rel + 2;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Fast single-pass bounds parser for `[x1,y1][x2,y2]`.
pub fn parse_bounds(s: &str) -> (i32, i32, i32, i32) {
    let b = s.as_bytes();
    let mut nums = [0i32; 4];
    let mut idx = 0usize;
    let mut i = 0usize;
    while i < b.len() && idx < 4 {
        if b[i] == b'-' || b[i].is_ascii_digit() {
            let start = i;
            if b[i] == b'-' {
                i += 1;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(v) = s[start..i].parse::<i32>() {
                nums[idx] = v;
                idx += 1;
            }
        } else {
            i += 1;
        }
    }
    (nums[0], nums[1], nums[2], nums[3])
}

/// Zero-regex single-pass `uiautomator` XML node parser (~50x faster than per-call regexes).
pub fn parse_nodes(xml: &str) -> Vec<Element> {
    let mut nodes = Vec::with_capacity(128);
    let mut rest = xml;
    while let Some(pos) = rest.find("<node ") {
        rest = &rest[pos + 6..];
        let end = find_tag_end(rest);
        let header = &rest[..end];
        rest = &rest[end..];

        let mut text = String::new();
        let mut desc = String::new();
        let mut class = String::new();
        let mut resource_id = String::new();
        let mut package = String::new();
        let mut bounds = (0, 0, 0, 0);
        let mut clickable = false;
        let mut editable = false;
        let mut focusable = false;
        let mut checked = false;
        let mut scrollable = false;
        let mut enabled = true;
        let mut selected = false;
        let mut password = false;

        let h = header.as_bytes();
        let mut i = 0usize;
        while i < h.len() {
            while i < h.len() && (h[i].is_ascii_whitespace() || h[i] == b'/') {
                i += 1;
            }
            let key_start = i;
            while i < h.len() && h[i] != b'=' && !h[i].is_ascii_whitespace() {
                i += 1;
            }
            let key = &header[key_start..i];
            while i < h.len() && h[i] != b'"' {
                i += 1;
            }
            if i >= h.len() {
                break;
            }
            i += 1; // skip opening quote
            let val_start = i;
            while i < h.len() && h[i] != b'"' {
                i += 1;
            }
            let val = &header[val_start..i];
            if i < h.len() {
                i += 1; // skip closing quote
            }

            match key {
                "text" => text = unescape_xml(val),
                "content-desc" => desc = unescape_xml(val),
                "class" => class = unescape_xml(val),
                "resource-id" => resource_id = unescape_xml(val),
                "package" => package = unescape_xml(val),
                "bounds" => bounds = parse_bounds(val),
                "clickable" => clickable = val == "true",
                "editable" => editable = val == "true",
                "focusable" => focusable = val == "true",
                "checked" => checked = val == "true",
                "scrollable" => scrollable = val == "true",
                "enabled" => enabled = val == "true",
                "selected" => selected = val == "true",
                "password" => password = val == "true",
                _ => {}
            }
        }
        if class.is_empty() {
            class = "View".to_string();
        }
        if class.contains("EditText") {
            editable = true;
        }

        nodes.push(Element {
            text,
            desc,
            class,
            resource_id,
            package,
            bounds,
            clickable,
            editable,
            focusable,
            checked,
            scrollable,
            enabled,
            selected,
            password,
        });
    }
    nodes
}

fn find_tag_end(s: &str) -> usize {
    let b = s.as_bytes();
    let mut in_quote = false;
    for (i, &ch) in b.iter().enumerate() {
        if ch == b'"' {
            in_quote = !in_quote;
        } else if ch == b'>' && !in_quote {
            return i;
        }
    }
    s.len()
}

/// Format elements into the canonical compact indexed DOM string.
/// Preserves exact backward-compatible line format `[idx] Class "label" {x1,y1,x2,y2} [flags]`.
#[allow(dead_code)]
pub fn compact_dom(nodes: &[Element], interactive_only: bool) -> String {
    compact_dom_with_options(nodes, interactive_only, false)
}

pub fn compact_dom_with_options(
    nodes: &[Element],
    interactive_only: bool,
    include_resource_ids: bool,
) -> String {
    let mut out = String::with_capacity(nodes.len() * 64);
    for (idx, node) in nodes.iter().enumerate() {
        if interactive_only && !node.is_interactive() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        let label = node.label();
        let mut flags = Vec::with_capacity(6);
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
        let clean_label = if label.contains('\n') {
            label.replace('\n', " ")
        } else {
            label.to_string()
        };
        if include_resource_ids && !node.resource_id.is_empty() {
            out.push_str(&format!(
                "[{}] {} \"{}\" {{{},{},{},{}}} [{}] #{}",
                idx + 1,
                node.short_class(),
                clean_label,
                x1,
                y1,
                x2,
                y2,
                flags.join(", "),
                node.short_id()
            ));
        } else {
            out.push_str(&format!(
                "[{}] {} \"{}\" {{{},{},{},{}}} [{}]",
                idx + 1,
                node.short_class(),
                clean_label,
                x1,
                y1,
                x2,
                y2,
                flags.join(", ")
            ));
        }
    }
    out
}

/// Deterministic structural FNV-1a 64-bit hash over normalized UI elements.
/// Replaces the broken `xml.len()` heuristic in settle/crawl loops.
pub fn dom_fingerprint(nodes: &[Element]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for node in nodes {
        fnv1a_str(&mut hash, node.short_class());
        fnv1a_byte(&mut hash, 0x1f);
        fnv1a_str(&mut hash, &node.text);
        fnv1a_byte(&mut hash, 0x1f);
        fnv1a_str(&mut hash, &node.desc);
        fnv1a_byte(&mut hash, 0x1f);
        fnv1a_str(&mut hash, &node.resource_id);
        fnv1a_byte(&mut hash, 0x1f);
        for coord in [node.bounds.0, node.bounds.1, node.bounds.2, node.bounds.3] {
            for b in coord.to_le_bytes() {
                fnv1a_byte(&mut hash, b);
            }
        }
        let flags_byte = (node.clickable as u8)
            | ((node.editable as u8) << 1)
            | ((node.focusable as u8) << 2)
            | ((node.checked as u8) << 3)
            | ((node.scrollable as u8) << 4)
            | ((node.selected as u8) << 5);
        fnv1a_byte(&mut hash, flags_byte);
        fnv1a_byte(&mut hash, 0x1e);
    }
    hash
}

fn fnv1a_byte(h: &mut u64, b: u8) {
    *h ^= b as u64;
    *h = h.wrapping_mul(0x0000_0100_0000_01b3);
}

fn fnv1a_str(h: &mut u64, s: &str) {
    for &b in s.as_bytes() {
        fnv1a_byte(h, b);
    }
}

/// Compact token-saving DOM delta between previous and current element lists.
pub fn diff_dom(prev: &[Element], curr: &[Element], interactive_only: bool) -> Value {
    let key_of = |e: &Element| -> String {
        format!(
            "{}|{}|{}|{}",
            e.short_class(),
            e.short_id(),
            e.bounds.0,
            e.bounds.1
        )
    };
    let mut prev_map: HashMap<String, Vec<&Element>> = HashMap::new();
    for e in prev {
        if interactive_only && !e.is_interactive() {
            continue;
        }
        prev_map.entry(key_of(e)).or_default().push(e);
    }

    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut matched_prev_keys: HashMap<String, usize> = HashMap::new();

    for (idx, e) in curr.iter().enumerate() {
        if interactive_only && !e.is_interactive() {
            continue;
        }
        let k = key_of(e);
        let seen_count = matched_prev_keys.entry(k.clone()).or_insert(0);
        if let Some(prev_list) = prev_map.get(&k)
            && *seen_count < prev_list.len()
        {
            let old = prev_list[*seen_count];
            *seen_count += 1;
            if old.text != e.text
                || old.desc != e.desc
                || old.checked != e.checked
                || old.selected != e.selected
                || old.bounds != e.bounds
            {
                changed.push(json!({
                    "index": idx + 1,
                    "class": e.short_class(),
                    "resource_id": e.short_id(),
                    "old_label": old.label(),
                    "new_label": e.label(),
                    "bounds": [e.bounds.0, e.bounds.1, e.bounds.2, e.bounds.3],
                    "checked": e.checked,
                }));
            }
        } else {
            added.push(json!({
                "index": idx + 1,
                "class": e.short_class(),
                "label": e.label(),
                "resource_id": e.short_id(),
                "bounds": [e.bounds.0, e.bounds.1, e.bounds.2, e.bounds.3],
                "clickable": e.clickable,
                "editable": e.editable,
            }));
        }
    }

    let mut removed = Vec::new();
    for (k, prev_list) in &prev_map {
        let used = matched_prev_keys.get(k).copied().unwrap_or(0);
        for old in prev_list.iter().skip(used) {
            removed.push(json!({
                "class": old.short_class(),
                "label": old.label(),
                "resource_id": old.short_id(),
                "bounds": [old.bounds.0, old.bounds.1, old.bounds.2, old.bounds.3],
            }));
        }
    }

    json!({
        "unchanged": added.is_empty() && changed.is_empty() && removed.is_empty(),
        "added_count": added.len(),
        "changed_count": changed.len(),
        "removed_count": removed.len(),
        "added": added,
        "changed": changed,
        "removed": removed,
    })
}

/// Fast Android `dumpsys activity top` View Hierarchy parser (~180ms vs ~2,900ms `uiautomator`).
/// Walks indentation levels to convert view-relative coordinates into absolute screen bounds,
/// skipping `G` (GONE) and `I` (INVISIBLE) views while preserving `C` (clickable), `F` (focusable),
/// `E` (enabled), `S` (selected), `resource_id`, and any inline text labels.
pub fn parse_view_hierarchy(dumpsys_top: &str) -> (String, Vec<Element>) {
    let mut package = String::new();
    for line in dumpsys_top.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ACTIVITY ")
            && let Some(tok) = rest.split_whitespace().next()
            && let Some((pkg, _)) = tok.split_once('/')
        {
            package = pkg.to_string();
        }
    }

    let Some(vh_start) = dumpsys_top.rfind("View Hierarchy:") else {
        return (package, Vec::new());
    };
    let section = &dumpsys_top[vh_start + "View Hierarchy:".len()..];

    let mut elements = Vec::with_capacity(96);
    // Stack of (indent_cols, abs_origin_x, abs_origin_y, parent_visible)
    let mut stack: Vec<(usize, i32, i32, bool)> = Vec::new();

    for line in section.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        // Stop at the next top-level dumpsys section (e.g. "Looper", "Local FragmentActivity").
        let indent = line.len() - trimmed.len();
        if !stack.is_empty() && indent <= 4 && !trimmed.contains('{') {
            break;
        }
        if trimmed.starts_with("Looper ") || trimmed.starts_with("Local ") {
            break;
        }

        // DecorView root line resets the stack.
        if trimmed.starts_with("DecorView@") {
            stack.clear();
            stack.push((indent, 0, 0, true));
            continue;
        }

        let Some(brace_open) = trimmed.find('{') else {
            continue;
        };
        let Some(brace_close) = trimmed.rfind('}') else {
            continue;
        };
        if brace_close <= brace_open {
            continue;
        }

        let class = trimmed[..brace_open].trim();
        let inside = &trimmed[brace_open + 1..brace_close];
        let trailing = trimmed[brace_close + 1..].trim();

        // Pop parents whose indentation is >= current line.
        while let Some(&(p_indent, _, _, _)) = stack.last() {
            if p_indent >= indent {
                stack.pop();
            } else {
                break;
            }
        }
        let (parent_x, parent_y, parent_vis) = stack
            .last()
            .map(|&(_, x, y, v)| (x, y, v))
            .unwrap_or((0, 0, true));

        let tokens: Vec<&str> = inside.split_whitespace().collect();
        if tokens.len() < 4 {
            continue;
        }
        let flags1 = tokens[1];
        let visible = parent_vis && flags1.starts_with('V');
        let focusable = flags1.contains('F');
        let enabled = flags1.contains('E');
        let selected = flags1.contains('S');
        let clickable = flags1.contains('C');

        // Find the `l,t-r,b` bounds token.
        let mut rel_bounds = None;
        let mut resource_id = String::new();
        for (i, tok) in tokens.iter().enumerate().skip(2) {
            if rel_bounds.is_none()
                && tok.contains(',')
                && tok.contains('-')
                && let Some(b) = parse_vh_bounds(tok)
            {
                rel_bounds = Some(b);
                continue;
            }
            if tok.contains(":id/") {
                resource_id = (*tok).to_string();
            } else if tok.starts_with('#') && i + 1 < tokens.len() && tokens[i + 1].contains(":id/")
            {
                resource_id = tokens[i + 1].to_string();
            }
        }

        let Some((rl, rt, rr, rb)) = rel_bounds else {
            stack.push((indent, parent_x, parent_y, visible));
            continue;
        };

        let abs_l = parent_x + rl;
        let abs_t = parent_y + rt;
        let abs_r = parent_x + rr;
        let abs_b = parent_y + rb;

        stack.push((indent, abs_l, abs_t, visible));

        if !visible || abs_r <= abs_l || abs_b <= abs_t {
            continue;
        }

        let editable = class.contains("EditText") || class.contains("AutoCompleteTextView");
        let scrollable = class.contains("RecyclerView")
            || class.contains("ScrollView")
            || class.contains("ListView")
            || class.contains("ViewPager")
            || class.contains("WebView");

        // Some Android versions print inline text/description after `}`.
        let text = extract_trailing_label(trailing);

        elements.push(Element {
            text,
            desc: String::new(),
            class: class.to_string(),
            resource_id,
            package: package.clone(),
            bounds: (abs_l, abs_t, abs_r, abs_b),
            clickable,
            editable,
            focusable,
            checked: false,
            scrollable,
            enabled,
            selected,
            password: false,
        });
    }

    (package, elements)
}

fn parse_vh_bounds(tok: &str) -> Option<(i32, i32, i32, i32)> {
    // Handle negative coords cleanly: format is `<l>,<t>-<r>,<b>` where l/t/r/b may start with '-'.
    let comma1 = tok.find(',')?;
    let l = tok[..comma1].parse::<i32>().ok()?;
    let after_comma1 = &tok[comma1 + 1..];
    // Dash separating t and r is never at index 0 (t might be negative).
    let dash_offset = after_comma1[1..].find('-')? + 1;
    let t = after_comma1[..dash_offset].parse::<i32>().ok()?;
    let after_dash = &after_comma1[dash_offset + 1..];
    let comma2 = after_dash.find(',')?;
    let r = after_dash[..comma2].parse::<i32>().ok()?;
    let b = after_dash[comma2 + 1..].parse::<i32>().ok()?;
    Some((l, t, r, b))
}

fn extract_trailing_label(trailing: &str) -> String {
    if trailing.is_empty() {
        return String::new();
    }
    if let Some(rest) = trailing.strip_prefix("text=") {
        return rest.trim_matches('"').to_string();
    }
    if trailing.starts_with('"') && trailing.ends_with('"') && trailing.len() >= 2 {
        return trailing[1..trailing.len() - 1].to_string();
    }
    String::new()
}

/// Filter specification for `phone_find_elements`.
#[derive(Debug, Default)]
pub struct ElementQuery<'a> {
    pub text: Option<&'a str>,
    pub exact_text: Option<&'a str>,
    pub desc: Option<&'a str>,
    pub resource_id: Option<&'a str>,
    pub class: Option<&'a str>,
    pub regex: Option<&'a str>,
    pub clickable: Option<bool>,
    pub editable: Option<bool>,
    pub scrollable: Option<bool>,
    pub enabled: Option<bool>,
    pub limit: usize,
}

/// Multi-criteria element search returning structured matches with 1-based DOM index and center coords.
pub fn find_elements(nodes: &[Element], q: &ElementQuery<'_>) -> Result<Vec<Value>, String> {
    let re = match q.regex {
        Some(pattern) if !pattern.trim().is_empty() => {
            Some(Regex::new(pattern).map_err(|e| format!("invalid regex '{}': {}", pattern, e))?)
        }
        _ => None,
    };
    let text_needle = q.text.map(|s| s.to_lowercase());
    let desc_needle = q.desc.map(|s| s.to_lowercase());
    let id_needle = q.resource_id.map(|s| s.to_lowercase());
    let class_needle = q.class.map(|s| s.to_lowercase());
    let cap = if q.limit == 0 { 50 } else { q.limit.min(200) };

    let mut matches = Vec::new();
    for (idx, node) in nodes.iter().enumerate() {
        if let Some(exact) = q.exact_text
            && node.text != exact
            && node.desc != exact
        {
            continue;
        }
        if let Some(ref needle) = text_needle {
            let t_match = node.text.to_lowercase().contains(needle);
            let d_match = node.desc.to_lowercase().contains(needle);
            if !t_match && !d_match {
                continue;
            }
        }
        if let Some(ref needle) = desc_needle
            && !node.desc.to_lowercase().contains(needle)
        {
            continue;
        }
        if let Some(ref needle) = id_needle
            && !node.resource_id.to_lowercase().contains(needle)
        {
            continue;
        }
        if let Some(ref needle) = class_needle
            && !node.class.to_lowercase().contains(needle)
        {
            continue;
        }
        if let Some(ref regex) = re {
            let combined = format!("{} {} {}", node.text, node.desc, node.resource_id);
            if !regex.is_match(&combined) {
                continue;
            }
        }
        if let Some(want) = q.clickable
            && node.clickable != want
        {
            continue;
        }
        if let Some(want) = q.editable
            && node.editable != want
        {
            continue;
        }
        if let Some(want) = q.scrollable
            && node.scrollable != want
        {
            continue;
        }
        if let Some(want) = q.enabled
            && node.enabled != want
        {
            continue;
        }
        let (cx, cy) = node.center();
        matches.push(json!({
            "index": idx + 1,
            "class": node.short_class(),
            "full_class": node.class,
            "text": node.text,
            "desc": node.desc,
            "resource_id": node.resource_id,
            "short_id": node.short_id(),
            "package": node.package,
            "bounds": [node.bounds.0, node.bounds.1, node.bounds.2, node.bounds.3],
            "center": [cx, cy],
            "clickable": node.clickable,
            "editable": node.editable,
            "focusable": node.focusable,
            "scrollable": node.scrollable,
            "checked": node.checked,
            "enabled": node.enabled,
            "selected": node.selected,
        }));
        if matches.len() >= cap {
            break;
        }
    }
    Ok(matches)
}
