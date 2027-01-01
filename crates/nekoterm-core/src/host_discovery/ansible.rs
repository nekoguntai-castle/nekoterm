//! Pure-Rust static Ansible inventory discovery (INI & YAML).
//!
//! Security & resource limits:
//! * ZERO subprocess or script execution — files starting with `#!` are refused with a clear
//!   message (*"dynamic inventory scripts are not executed for security"*).
//! * Reads only regular local files via [`crate::platform::open_regular_nofollow`] after checking
//!   [`crate::platform::is_unc_or_device_path`].
//! * Enforces [`MAX_INVENTORY_FILE_BYTES`] (2 MiB per file), [`MAX_INVENTORY_FILES`] (16 files),
//!   and [`MAX_PATTERN_EXPANSION`] (256 hosts per range pattern) so hostile patterns like
//!   `host[0:9999999]` cannot OOM.
//! * Uses the bounded pure-Rust YAML subset parser ([`super::yaml_subset`]) which rejects
//!   anchors (`&`) and aliases (`*`).
//! * Skips non-SSH `ansible_connection` targets (`local`, `docker`, `kubectl`, `winrm`, etc.).

use super::yaml_subset::{self, YamlValue};
use super::{
    DiscoveredHost, DiscoveryConfig, HostConnect, HostPlatform, HostSource, MAX_TAGS_PER_HOST,
    PROBE_ITEMS, SourceStatus, sanitize_text, sort_hosts, validate_host_or_ip, validate_username,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::Path;

/// Maximum bytes read from a single Ansible inventory file (2 MiB).
pub const MAX_INVENTORY_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum inventory files loaded in one discovery refresh.
pub const MAX_INVENTORY_FILES: usize = 16;
/// Maximum hosts produced by a single range pattern (e.g. `web[01:10]`).
pub const MAX_PATTERN_EXPANSION: usize = 256;
/// Hard cap on total distinct hosts retained inside [`InventoryModel`] while parsing a file,
/// preventing memory amplification from many wide range patterns in a single inventory.
pub const MAX_MODEL_HOSTS: usize = 4096;

/// Expand a bounded Ansible host pattern such as `web[01:03].example.com` or `db-[a:c]` or
/// `node[0:6:2]`. Refuses patterns expanding past [`MAX_PATTERN_EXPANSION`].
pub fn expand_ansible_pattern(pattern: &str) -> Result<Vec<String>, String> {
    let mut results = vec![pattern.to_string()];
    // Expand at most 4 bracket ranges per pattern to avoid combinatorial blowup.
    for _ in 0..4 {
        let mut expanded_any = false;
        let mut next = Vec::new();
        for item in results {
            if let Some((prefix, range_body, suffix)) = split_first_range(&item) {
                expanded_any = true;
                let parts = parse_range_body(range_body)?;
                if next.len().saturating_add(parts.len()) > MAX_PATTERN_EXPANSION {
                    return Err(format!(
                        "Ansible host pattern expands past {MAX_PATTERN_EXPANSION} hosts"
                    ));
                }
                for p in parts {
                    next.push(format!("{prefix}{p}{suffix}"));
                }
            } else {
                next.push(item);
            }
        }
        results = next;
        if !expanded_any {
            break;
        }
    }
    if results.len() > MAX_PATTERN_EXPANSION {
        return Err(format!(
            "Ansible host pattern expands past {MAX_PATTERN_EXPANSION} hosts"
        ));
    }
    Ok(results)
}

fn split_first_range(s: &str) -> Option<(&str, &str, &str)> {
    let open = s.find('[')?;
    let rest = &s[open + 1..];
    let close_rel = rest.find(']')?;
    let body = &rest[..close_rel];
    // Only treat `[a:b]` or `[a:b:s]` as Ansible range; leave IPv6 `[::1]` alone if it has `::`.
    if !body.contains(':') || body.contains("::") {
        return None;
    }
    Some((&s[..open], body, &rest[close_rel + 1..]))
}

fn parse_range_body(body: &str) -> Result<Vec<String>, String> {
    let segs: Vec<&str> = body.split(':').collect();
    if !(2..=3).contains(&segs.len()) {
        return Err(format!("invalid Ansible range [{body}]"));
    }
    let start_s = segs[0];
    let end_s = segs[1];
    let stride: usize = if segs.len() == 3 {
        let st: usize = segs[2]
            .parse()
            .map_err(|_| format!("invalid range stride in [{body}]"))?;
        if st == 0 {
            return Err(format!("zero range stride in [{body}]"));
        }
        st
    } else {
        1
    };

    // Numeric range: e.g. `01:03` or `1:10:2`.
    if !start_s.is_empty()
        && !end_s.is_empty()
        && start_s.bytes().all(|b| b.is_ascii_digit())
        && end_s.bytes().all(|b| b.is_ascii_digit())
    {
        let start: u64 = start_s
            .parse()
            .map_err(|_| format!("invalid numeric range [{body}]"))?;
        let end: u64 = end_s
            .parse()
            .map_err(|_| format!("invalid numeric range [{body}]"))?;
        if end < start {
            return Err(format!("descending numeric range [{body}]"));
        }
        let count = ((end - start) / stride as u64) + 1;
        if count > MAX_PATTERN_EXPANSION as u64 {
            return Err(format!(
                "Ansible range [{body}] exceeds maximum expansion ({MAX_PATTERN_EXPANSION})"
            ));
        }
        let width = if start_s.starts_with('0') && start_s.len() > 1 {
            start_s.len()
        } else {
            0
        };
        let mut out = Vec::with_capacity(count as usize);
        let mut v = start;
        while v <= end {
            if width > 0 {
                out.push(format!("{v:0width$}"));
            } else {
                out.push(v.to_string());
            }
            match v.checked_add(stride as u64) {
                Some(n) => v = n,
                None => break,
            }
        }
        return Ok(out);
    }

    // Single ASCII letter range: e.g. `a:d` or `A:D`.
    if start_s.len() == 1 && end_s.len() == 1 {
        let a = start_s.as_bytes()[0];
        let b = end_s.as_bytes()[0];
        let same_case = (a.is_ascii_lowercase() && b.is_ascii_lowercase())
            || (a.is_ascii_uppercase() && b.is_ascii_uppercase());
        if same_case && b >= a {
            let mut out = Vec::new();
            let mut c = a;
            while c <= b {
                out.push((c as char).to_string());
                if out.len() > MAX_PATTERN_EXPANSION {
                    return Err(format!(
                        "Ansible range [{body}] exceeds maximum expansion ({MAX_PATTERN_EXPANSION})"
                    ));
                }
                match u8::try_from(stride).ok().and_then(|s| c.checked_add(s)) {
                    Some(n) => c = n,
                    None => break,
                }
            }
            return Ok(out);
        }
    }

    Err(format!("unsupported Ansible range [{body}]"))
}

#[derive(Default)]
struct InventoryModel {
    /// Group name -> child group names.
    children: HashMap<String, BTreeSet<String>>,
    /// Group name -> vars defined on that group.
    group_vars: HashMap<String, BTreeMap<String, String>>,
    /// Group name -> hosts directly listed in that group.
    group_hosts: HashMap<String, BTreeSet<String>>,
    /// Host inventory name -> direct host vars (inline or YAML host map).
    host_vars: BTreeMap<String, BTreeMap<String, String>>,
}

impl InventoryModel {
    fn ensure_group(&mut self, name: &str) {
        self.group_hosts.entry(name.to_string()).or_default();
    }

    fn add_host_to_group(
        &mut self,
        group: &str,
        host: &str,
        vars: BTreeMap<String, String>,
    ) -> bool {
        if !self.host_vars.contains_key(host) && self.host_vars.len() >= MAX_MODEL_HOSTS {
            return false;
        }
        self.group_hosts
            .entry(group.to_string())
            .or_default()
            .insert(host.to_string());
        let entry = self.host_vars.entry(host.to_string()).or_default();
        for (k, v) in vars {
            entry.insert(k, v);
        }
        true
    }

    /// Compute parent groups for every group (with cycle protection) and resolve all hosts.
    fn materialize(&self, source_label: &str) -> Vec<DiscoveredHost> {
        // Reverse map: child_group -> set of direct parent groups.
        let mut parents_of: HashMap<&str, Vec<&str>> = HashMap::new();
        for (parent, kids) in &self.children {
            for kid in kids {
                parents_of
                    .entry(kid.as_str())
                    .or_default()
                    .push(parent.as_str());
            }
        }

        // For each host, collect direct groups and all transitive ancestor groups (with cycle guard).
        let mut host_direct_groups: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for (grp, hosts) in &self.group_hosts {
            for h in hosts {
                host_direct_groups
                    .entry(h.as_str())
                    .or_default()
                    .insert(grp.as_str());
            }
        }

        let mut out = Vec::new();
        for (inv_name, direct_vars) in &self.host_vars {
            if out.len() >= PROBE_ITEMS {
                break;
            }
            let direct_groups = host_direct_groups
                .get(inv_name.as_str())
                .cloned()
                .unwrap_or_default();

            // BFS upwards from direct groups to compute ancestor depth (0 = direct group, 1 = parent...).
            let mut group_depth: HashMap<&str, usize> = HashMap::new();
            let mut queue: std::collections::VecDeque<(&str, usize)> =
                std::collections::VecDeque::new();
            for g in &direct_groups {
                group_depth.insert(*g, 0);
                queue.push_back((*g, 0));
            }
            while let Some((g, d)) = queue.pop_front() {
                if let Some(ps) = parents_of.get(g) {
                    for &p in ps {
                        if !group_depth.contains_key(p) {
                            group_depth.insert(p, d + 1);
                            queue.push_back((p, d + 1));
                        }
                    }
                }
            }

            // Merge vars in ascending precedence:
            // all:vars -> deepest ancestor groups -> closer parent groups -> direct groups -> host vars.
            let mut merged: BTreeMap<String, String> = BTreeMap::new();
            if let Some(all_vars) = self.group_vars.get("all") {
                for (k, v) in all_vars {
                    merged.insert(k.clone(), v.clone());
                }
            }
            let mut ordered_groups: Vec<(&str, usize)> =
                group_depth.iter().map(|(&g, &d)| (g, d)).collect();
            // Deeper ancestors first (higher d), deterministic name tie-break; child groups override parents.
            ordered_groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            for (g, _) in &ordered_groups {
                if *g == "all" {
                    continue;
                }
                if let Some(gvars) = self.group_vars.get(*g) {
                    for (k, v) in gvars {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
            for (k, v) in direct_vars {
                merged.insert(k.clone(), v.clone());
            }

            // Skip non-SSH transports.
            if let Some(conn) = merged.get("ansible_connection") {
                let c = conn.trim().to_ascii_lowercase();
                if !c.is_empty()
                    && !matches!(c.as_str(), "ssh" | "smart" | "paramiko" | "paramiko_ssh")
                {
                    continue;
                }
            }

            let raw_host = merged
                .get("ansible_host")
                .or_else(|| merged.get("ansible_ssh_host"))
                .map(String::as_str)
                .unwrap_or(inv_name.as_str())
                .trim();

            if !validate_host_or_ip(raw_host) {
                continue;
            }

            let port: u16 = merged
                .get("ansible_port")
                .or_else(|| merged.get("ansible_ssh_port"))
                .and_then(|s| s.trim().parse::<u16>().ok())
                .filter(|&p| p > 0)
                .unwrap_or(22);

            let user = merged
                .get("ansible_user")
                .or_else(|| merged.get("ansible_ssh_user"))
                .map(|s| s.trim())
                .filter(|u| validate_username(u))
                .map(str::to_string);

            let mut tags: Vec<String> = group_depth
                .keys()
                .copied()
                .filter(|g| *g != "all" && *g != "ungrouped")
                .map(|g| sanitize_text(g, 48))
                .filter(|g| !g.is_empty())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .take(MAX_TAGS_PER_HOST)
                .collect();
            if tags.is_empty() && group_depth.contains_key("all") {
                tags.push("all".to_string());
            }

            let clean_name = sanitize_text(inv_name, 128);
            let display_name = if clean_name.is_empty() {
                raw_host.to_string()
            } else {
                clean_name.clone()
            };
            let id = format!("ansible:{display_name}");

            let mut detail_parts = vec![format!("Ansible · {source_label}")];
            if port != 22 {
                detail_parts.push(format!("port {port}"));
            }
            if let Some(u) = &user {
                detail_parts.push(format!("user {u}"));
            }

            out.push(DiscoveredHost {
                source: HostSource::Ansible,
                id,
                name: display_name,
                address: raw_host.to_string(),
                detail: detail_parts.join(" · "),
                tags,
                online: true,
                platform: HostPlatform::Unix,
                connect: HostConnect::Ssh {
                    host: raw_host.to_string(),
                    port,
                    user,
                },
            });
        }
        sort_hosts(&mut out);
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IniSectionKind {
    Hosts,
    Vars,
    Children,
}

/// Split an INI host line into whitespace-delimited tokens while keeping quoted values intact,
/// stopping at unquoted `#` or `;` comments.
fn tokenize_ini_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in line.chars() {
        if in_double {
            if escaped {
                cur.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' | ';' if cur.is_empty() => break,
            c if c.is_ascii_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn unquote_ini_val(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Split `host:port` shorthand if present (leaving `[::1]:port` and plain IPv6 `::1` intact).
fn split_host_port_shorthand(token: &str) -> (&str, Option<u16>) {
    if let Some(rest) = token.strip_prefix('[') {
        if let Some((addr, port_s)) = rest.split_once("]:")
            && let Ok(p) = port_s.parse::<u16>()
            && p > 0
        {
            return (addr, Some(p));
        }
        return (token, None);
    }
    // Single `:` -> host:port (IPv6 has >= 2 colons).
    if token.matches(':').count() == 1
        && let Some((host, port_s)) = token.split_once(':')
        && let Ok(p) = port_s.parse::<u16>()
        && p > 0
    {
        return (host, Some(p));
    }
    (token, None)
}

/// Parse an Ansible INI static inventory string.
pub fn parse_ansible_ini(content: &str, source_label: &str) -> Result<Vec<DiscoveredHost>, String> {
    let mut model = InventoryModel::default();
    let mut cur_group = "ungrouped".to_string();
    let mut cur_kind = IniSectionKind::Hosts;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let header = inner.trim();
            if let Some((grp, suffix)) = header.split_once(':') {
                cur_group = grp.trim().to_string();
                cur_kind = match suffix.trim() {
                    "vars" => IniSectionKind::Vars,
                    "children" => IniSectionKind::Children,
                    _ => IniSectionKind::Hosts,
                };
            } else {
                cur_group = header.to_string();
                cur_kind = IniSectionKind::Hosts;
            }
            if !cur_group.is_empty() {
                model.ensure_group(&cur_group);
            }
            continue;
        }

        match cur_kind {
            IniSectionKind::Vars => {
                // Strip inline `#` or `;` comments unless inside quotes.
                let clean = strip_ini_var_comment(line);
                if let Some((k, v)) = clean.split_once('=') {
                    let key = k.trim();
                    let val = unquote_ini_val(v);
                    if !key.is_empty() {
                        model
                            .group_vars
                            .entry(cur_group.clone())
                            .or_default()
                            .insert(key.to_string(), val);
                    }
                }
            }
            IniSectionKind::Children => {
                let child = strip_ini_var_comment(line).trim();
                if !child.is_empty() {
                    model.ensure_group(child);
                    model
                        .children
                        .entry(cur_group.clone())
                        .or_default()
                        .insert(child.to_string());
                }
            }
            IniSectionKind::Hosts => {
                let tokens = tokenize_ini_line(line);
                let Some(host_token) = tokens.first() else {
                    continue;
                };
                let mut vars = BTreeMap::new();
                for tok in tokens.iter().skip(1) {
                    if let Some((k, v)) = tok.split_once('=') {
                        vars.insert(k.trim().to_string(), v.to_string());
                    }
                }
                let (host_pattern, shorthand_port) = split_host_port_shorthand(host_token);
                if let Some(p) = shorthand_port {
                    vars.entry("ansible_port".to_string())
                        .or_insert_with(|| p.to_string());
                }
                let expanded = expand_ansible_pattern(host_pattern)?;
                for h in expanded {
                    if !model.add_host_to_group(&cur_group, &h, vars.clone()) {
                        break;
                    }
                }
            }
        }
    }

    Ok(model.materialize(source_label))
}

fn strip_ini_var_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' | ';' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
    }
    line
}

fn yaml_scalar_to_string(v: &YamlValue) -> Option<String> {
    match v {
        YamlValue::Str(s) => Some(s.clone()),
        YamlValue::Int(i) => Some(i.to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn extract_yaml_vars(v: &YamlValue) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(map) = v.as_map() {
        for (k, val) in map {
            if let Some(s) = yaml_scalar_to_string(val) {
                out.insert(k.clone(), s);
            }
        }
    }
    out
}

fn ingest_yaml_group(
    model: &mut InventoryModel,
    group_name: &str,
    node: &YamlValue,
    depth: usize,
) -> Result<(), String> {
    if depth > yaml_subset::MAX_DEPTH {
        return Err("Ansible YAML group nesting exceeds limit".into());
    }
    model.ensure_group(group_name);
    let Some(map) = node.as_map() else {
        return Ok(());
    };
    for (k, v) in map {
        match k.as_str() {
            "vars" => {
                let vars = extract_yaml_vars(v);
                model
                    .group_vars
                    .entry(group_name.to_string())
                    .or_default()
                    .extend(vars);
            }
            "hosts" => {
                if let Some(hmap) = v.as_map() {
                    for (host_pattern, host_val) in hmap {
                        let vars = extract_yaml_vars(host_val);
                        let expanded = expand_ansible_pattern(host_pattern)?;
                        for h in expanded {
                            if !model.add_host_to_group(group_name, &h, vars.clone()) {
                                break;
                            }
                        }
                    }
                }
            }
            "children" => {
                if let Some(cmap) = v.as_map() {
                    for (child_name, child_val) in cmap {
                        model
                            .children
                            .entry(group_name.to_string())
                            .or_default()
                            .insert(child_name.clone());
                        ingest_yaml_group(model, child_name, child_val, depth + 1)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parse an Ansible YAML static inventory string (via bounded pure-Rust YAML subset parser).
pub fn parse_ansible_yaml(
    content: &str,
    source_label: &str,
) -> Result<Vec<DiscoveredHost>, String> {
    let root = yaml_subset::parse_yaml(content)?;
    let mut model = InventoryModel::default();
    if let Some(top_map) = root.as_map() {
        for (group_name, group_val) in top_map {
            ingest_yaml_group(&mut model, group_name, group_val, 0)?;
        }
    }
    Ok(model.materialize(source_label))
}

fn looks_like_yaml(path: &Path, content: &str) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && (ext.eq_ignore_ascii_case("yml") || ext.eq_ignore_ascii_case("yaml"))
    {
        return true;
    }
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        return t == "---" || t.starts_with("all:");
    }
    false
}

/// Read and parse a single static Ansible inventory file safely (no symlinks, no UNC/devices,
/// 2 MiB cap, no dynamic `#!` script execution).
pub fn load_ansible_file(path: &Path) -> Result<Vec<DiscoveredHost>, String> {
    if crate::platform::is_unc_or_device_path(path) {
        return Err("network (UNC) and device paths are refused for Ansible inventories".into());
    }
    let file = crate::platform::open_regular_nofollow(path)
        .map_err(|e| sanitize_text(&format!("could not open {}: {e}", path.display()), 200))?;
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_INVENTORY_FILE_BYTES
    {
        return Err(format!(
            "{} exceeds 2 MiB limit",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("inventory file")
        ));
    }

    let mut raw = Vec::new();
    file.take(MAX_INVENTORY_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| sanitize_text(&format!("failed to read inventory: {e}"), 200))?;
    if raw.len() as u64 > MAX_INVENTORY_FILE_BYTES {
        return Err("inventory file exceeds 2 MiB limit".into());
    }
    if raw.iter().take(4096).any(|&b| b == 0) {
        return Err("binary files are not valid Ansible static inventories".into());
    }
    let content =
        String::from_utf8(raw).map_err(|_| "inventory file is not valid UTF-8 text".to_string())?;

    if content.trim_start_matches('\u{feff}').starts_with("#!") {
        return Err(
            "dynamic inventory scripts (#!) are not executed for security; provide a static INI or YAML file"
                .into(),
        );
    }

    let label = sanitize_text(
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("inventory"),
        48,
    );
    if looks_like_yaml(path, &content) {
        parse_ansible_yaml(&content, &label)
    } else {
        parse_ansible_ini(&content, &label)
    }
}

/// Discover hosts from user-configured static Ansible inventory files.
pub fn discover(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.ansible {
        return (SourceStatus::Disabled, Vec::new());
    }
    if config.ansible_paths.is_empty() {
        return (
            SourceStatus::Unavailable("No Ansible inventory files configured".into()),
            Vec::new(),
        );
    }

    let mut hosts = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut errors = Vec::new();
    let mut ok_count = 0usize;

    for path in config.ansible_paths.iter().take(MAX_INVENTORY_FILES) {
        match load_ansible_file(path) {
            Ok(list) => {
                ok_count += 1;
                for h in list {
                    if hosts.len() >= PROBE_ITEMS {
                        break;
                    }
                    if seen_ids.insert(h.id.clone()) {
                        hosts.push(h);
                    }
                }
            }
            Err(err) => {
                errors.push(sanitize_text(&err, 120));
            }
        }
    }

    sort_hosts(&mut hosts);
    if errors.is_empty() {
        (SourceStatus::Ok, hosts)
    } else if ok_count > 0 {
        (SourceStatus::Partial(errors.join("; ")), hosts)
    } else {
        (SourceStatus::Error(errors.join("; ")), Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_numeric_alpha_and_strided_ranges_with_cap() {
        assert_eq!(
            expand_ansible_pattern("web[01:03].local").unwrap(),
            vec!["web01.local", "web02.local", "web03.local"]
        );
        assert_eq!(
            expand_ansible_pattern("db-[a:c]").unwrap(),
            vec!["db-a", "db-b", "db-c"]
        );
        assert_eq!(
            expand_ansible_pattern("n[0:4:2]").unwrap(),
            vec!["n0", "n2", "n4"]
        );
        // Stride >= 256 on single-char range must not truncate via `as u8` into stride 0!
        assert_eq!(
            expand_ansible_pattern("host[a:z:256]").unwrap(),
            vec!["hosta"]
        );
        assert!(expand_ansible_pattern("boom[0:999999]").is_err());
    }

    #[test]
    fn model_caps_total_distinct_hosts_to_prevent_memory_amplification() {
        let mut ini = String::from("[fleet]\n");
        // 30 lines * 200 hosts = 6,000 distinct hosts > MAX_MODEL_HOSTS (4096).
        for g in 0..30 {
            ini.push_str(&format!("g{g}-n[001:200].internal\n"));
        }
        let hosts = parse_ansible_ini(&ini, "big.ini").unwrap();
        assert_eq!(hosts.len(), PROBE_ITEMS);
    }

    #[test]
    fn parses_ini_with_children_inheritance_cycles_shorthand_and_skips_local() {
        let ini = r#"
# Ungrouped host with shorthand port
bastion.example.com:2222 ansible_user=ops

[web]
web[01:02].internal ansible_user="deploy" # inline comment
localbox ansible_connection=local

[web:vars]
ansible_port=2200

[prod:children]
web
cycle_a

[prod:vars]
ansible_user=fallback

[cycle_a:children]
prod
"#;
        let hosts = parse_ansible_ini(ini, "hosts.ini").unwrap();
        assert_eq!(hosts.len(), 3, "{hosts:?}");
        let bastion = hosts
            .iter()
            .find(|h| h.name == "bastion.example.com")
            .unwrap();
        assert_eq!(
            bastion.connect,
            HostConnect::Ssh {
                host: "bastion.example.com".into(),
                port: 2222,
                user: Some("ops".into()),
            }
        );

        let web01 = hosts.iter().find(|h| h.name == "web01.internal").unwrap();
        // Direct host var `deploy` overrides group var `fallback`; group var port 2200 applies.
        assert_eq!(
            web01.connect,
            HostConnect::Ssh {
                host: "web01.internal".into(),
                port: 2200,
                user: Some("deploy".into()),
            }
        );
        assert!(web01.tags.contains(&"web".to_string()));
        assert!(web01.tags.contains(&"prod".to_string()));
        // `localbox` with ansible_connection=local must be excluded.
        assert!(!hosts.iter().any(|h| h.name == "localbox"));
    }

    #[test]
    fn parses_yaml_inventory_and_rejects_anchors() {
        let yaml = r#"
all:
  vars:
    ansible_user: ubuntu
  children:
    app:
      vars:
        ansible_port: 2222
      hosts:
        app01:
          ansible_host: 10.20.0.10
        app02:
          ansible_host: 10.20.0.11
          ansible_user: root
        skipme:
          ansible_connection: winrm
          ansible_host: 10.20.0.12
"#;
        let hosts = parse_ansible_yaml(yaml, "inventory.yml").unwrap();
        assert_eq!(hosts.len(), 2);
        let app01 = hosts.iter().find(|h| h.name == "app01").unwrap();
        assert_eq!(
            app01.connect,
            HostConnect::Ssh {
                host: "10.20.0.10".into(),
                port: 2222,
                user: Some("ubuntu".into()),
            }
        );
        assert_eq!(app01.tags, vec!["app"]);

        let app02 = hosts.iter().find(|h| h.name == "app02").unwrap();
        assert_eq!(
            app02.connect,
            HostConnect::Ssh {
                host: "10.20.0.11".into(),
                port: 2222,
                user: Some("root".into()),
            }
        );

        assert!(parse_ansible_yaml("all: &a\n  children: *a\n", "bad.yml").is_err());
    }

    #[test]
    fn load_ansible_file_refuses_shebang_scripts_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("dyn.py");
        std::fs::write(&script, "#!/usr/bin/env python3\nprint('{}')\n").unwrap();
        let err = load_ansible_file(&script).unwrap_err();
        assert!(err.contains("not executed for security"), "{err}");

        let bin = dir.path().join("bin.inv");
        std::fs::write(&bin, b"\x00\x01\x02binary").unwrap();
        assert!(load_ansible_file(&bin).is_err());
    }
}
