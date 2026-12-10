//! Prod Shield: shared environment-label classification, pre-Enter command firewall,
//! cross-environment broadcast guard, and settings accessors for Production safety rails.
//!
//! Everything here is pure logic with no GPUI window or store I/O so every rule and edge case is
//! directly unit tested.

use crate::ui::panes::PaneId;
use nekoterm_store::env_label;
use nekoterm_store::settings::AppSettings;

/// Generic `ui.*` settings keys (absent means default).
pub const FIREWALL_KEY: &str = "ui.prod_shield_firewall";
pub const CUSTOM_RULES_KEY: &str = "ui.prod_shield_custom_rules";
pub const BROADCAST_GUARD_KEY: &str = "ui.prod_shield_broadcast_guard";
pub const SFTP_LOCK_KEY: &str = "ui.prod_shield_sftp_lock";

/// Storage and UI bounds for custom command firewall rules.
pub const MAX_CUSTOM_RULES: usize = 64;
pub const MAX_CUSTOM_RULE_CHARS: usize = 200;

/// Maximum recursion depth when inspecting `sh -c "..."` / `bash -c "..."` payloads. Deeper text is
/// refused when it still names a guarded command (`inspect_nested`).
const MAX_SUBSHELL_DEPTH: usize = 3;

/// What happens when starting a broadcast that mixes Production and non-Production panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BroadcastGuardMode {
    /// Ask in a dangerous confirmation dialog ("Broadcast anyway" vs "Exclude PROD panes").
    #[default]
    Confirm,
    /// Refuse to start the mixed broadcast and show a warning toast.
    Block,
    /// Allow mixed broadcasts without asking.
    Off,
}

impl BroadcastGuardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Block => "block",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "block" => Self::Block,
            "off" => Self::Off,
            _ => Self::Confirm,
        }
    }
}

/// Whether the pre-Enter / paste / quick-command firewall is enabled (absent -> `true`).
pub fn firewall_enabled(s: &AppSettings) -> bool {
    s.extra
        .get(FIREWALL_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

pub fn set_firewall_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.remove(FIREWALL_KEY);
    } else {
        s.extra.insert(FIREWALL_KEY.to_string(), false.into());
    }
}

/// Bounded list of user-defined case-insensitive command firewall patterns.
pub fn custom_rules(s: &AppSettings) -> Vec<String> {
    let Some(arr) = s.extra.get(CUSTOM_RULES_KEY).and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|r| {
            !r.is_empty()
                && r.chars().count() <= MAX_CUSTOM_RULE_CHARS
                && !r.chars().any(char::is_control)
        })
        .take(MAX_CUSTOM_RULES)
        .map(str::to_string)
        .collect()
}

pub fn set_custom_rules(s: &mut AppSettings, rules: Vec<String>) {
    if rules.is_empty() {
        s.extra.remove(CUSTOM_RULES_KEY);
    } else {
        let vals: Vec<serde_json::Value> = rules
            .into_iter()
            .take(MAX_CUSTOM_RULES)
            .map(serde_json::Value::String)
            .collect();
        s.extra
            .insert(CUSTOM_RULES_KEY.to_string(), serde_json::Value::Array(vals));
    }
}

/// Parse comma- or newline-separated custom rules typed in Settings.
pub fn parse_custom_rules_input(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for piece in raw.split([',', '\n']) {
        let trimmed = piece.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().any(char::is_control) {
            return Err("Custom rules cannot contain control characters.".into());
        }
        if trimmed.chars().count() > MAX_CUSTOM_RULE_CHARS {
            return Err(format!(
                "Each custom rule must be at most {MAX_CUSTOM_RULE_CHARS} characters."
            ));
        }
        if out.len() >= MAX_CUSTOM_RULES {
            return Err(format!(
                "At most {MAX_CUSTOM_RULES} custom rules are allowed."
            ));
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

pub fn format_custom_rules_input(rules: &[String]) -> String {
    rules.join(", ")
}

/// Cross-environment broadcast guard mode (absent -> `Confirm`).
pub fn broadcast_guard(s: &AppSettings) -> BroadcastGuardMode {
    s.extra
        .get(BROADCAST_GUARD_KEY)
        .and_then(|v| v.as_str())
        .map_or(BroadcastGuardMode::Confirm, BroadcastGuardMode::parse)
}

pub fn set_broadcast_guard(s: &mut AppSettings, mode: BroadcastGuardMode) {
    if mode == BroadcastGuardMode::Confirm {
        s.extra.remove(BROADCAST_GUARD_KEY);
    } else {
        s.extra
            .insert(BROADCAST_GUARD_KEY.to_string(), mode.as_str().into());
    }
}

/// Whether SFTP Prod-Lock is enabled on Production hosts (absent -> `true`).
pub fn sftp_lock_enabled(s: &AppSettings) -> bool {
    s.extra
        .get(SFTP_LOCK_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

pub fn set_sftp_lock_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.remove(SFTP_LOCK_KEY);
    } else {
        s.extra.insert(SFTP_LOCK_KEY.to_string(), false.into());
    }
}

/// Resolved environment classification of a pane (shared source of truth with `tab_mark`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneEnv {
    pub is_production: bool,
    pub label_id: Option<String>,
    pub label_name: Option<String>,
}

impl PaneEnv {
    pub const NONE: Self = Self {
        is_production: false,
        label_id: None,
        label_name: None,
    };

    pub fn from_label(label: Option<&env_label::EnvLabel>) -> Self {
        match label {
            Some(l) => Self {
                is_production: l.id == env_label::PRODUCTION,
                label_id: Some(l.id.clone()),
                label_name: Some(l.name.clone()),
            },
            None => Self::NONE,
        }
    }
}

/// The command firewall reads the line at the cursor when Enter is pressed. With prompt marks
/// (OSC 133, shell integration) it knows where the command starts; without them it only has
/// the screen, so a command typed over several lines or after a long prompt may be seen in
/// part. A Production pane in that state is "limited": the badge says so.
pub fn firewall_limited(is_production: bool, firewall_on: bool, marks_seen: bool) -> bool {
    is_production && firewall_on && !marks_seen
}

/// The word added to the Production badge of a limited pane.
pub const LIMITED_WORD: &str = "limited";

/// What the tooltip says about a limited pane.
pub const LIMITED_TIP: &str = "Prod Shield is limited here: this shell sends no prompt marks (shell integration), so a command is read from the screen and may be checked in part. Palette: Show shell integration setup.";

/// The badge text of a limited pane: `PROD` becomes `PROD limited`; no badge text stays none.
pub fn limited_badge(badge: Option<String>) -> Option<String> {
    badge.map(|b| format!("{b} {LIMITED_WORD}"))
}

/// Classification of a broadcast target set by Production membership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BroadcastMix {
    NoProd,
    AllProd {
        prod_count: usize,
    },
    Mixed {
        prod_panes: Vec<PaneId>,
        other_panes: Vec<PaneId>,
    },
}

/// Classify a set of candidate or active broadcast panes by whether each is marked Production.
pub fn classify_broadcast_mix(panes: &[(PaneId, bool)]) -> BroadcastMix {
    let mut prod_panes = Vec::new();
    let mut other_panes = Vec::new();
    for &(id, is_prod) in panes {
        if is_prod {
            prod_panes.push(id);
        } else {
            other_panes.push(id);
        }
    }
    if prod_panes.is_empty() {
        BroadcastMix::NoProd
    } else if other_panes.is_empty() {
        BroadcastMix::AllProd {
            prod_count: prod_panes.len(),
        }
    } else {
        BroadcastMix::Mixed {
            prod_panes,
            other_panes,
        }
    }
}

/// Whether a keystroke submits the current command line in a shell.
/// Matches Enter / NumpadEnter (without Ctrl/Alt/Platform) and Ctrl+M / Ctrl+J.
pub fn is_submit_key(key: &str, ctrl: bool, alt: bool, shift: bool, platform: bool) -> bool {
    if alt || platform {
        return false;
    }
    match key {
        "enter" | "numpadenter" => !ctrl,
        k if k.eq_ignore_ascii_case("m") || k.eq_ignore_ascii_case("j") => ctrl && !shift,
        _ => false,
    }
}

/// A destructive command matched by the Prod Shield firewall.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallHit {
    pub rule: &'static str,
    pub detail: String,
    pub matched_segment: String,
}

/// Strip a leading interactive shell or database prompt prefix (e.g. `user@prod:~$ `,
/// `[root@prod ~]# `, `PS C:\> `, `mysql> `, `postgres=# `, `$ `, `# `) when reading the grid
/// without an OSC 133;B mark. Leaves plain commands (including commands containing redirections
/// like `echo hi > /tmp/x`) untouched.
pub fn strip_prompt_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return trimmed;
    }
    // Single-character standalone prompts: "$ cmd", "# cmd", "% cmd", "> cmd", "❯ cmd", "➜ cmd".
    for prefix in ["$ ", "# ", "% ", "> ", "\u{276f} ", "\u{279c} ", ">>> "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.trim_start();
        }
    }
    // Never strip if the line already starts with a known command or variable assignment.
    let first_word = trimmed.split_whitespace().next().unwrap_or("");
    if looks_like_command_start(first_word) {
        return trimmed;
    }

    // Look for a prompt terminator (`$ `, `# `, `% `, `=# `, `=> `, `> `, `❯ `, `➜ `) within the
    // first 80 characters. We require the prefix before the terminator to look like a prompt
    // (no quotes, no pipes/semicolons, and for `> ` specifically it must resemble a prompt such as
    // `PS ...>`, `C:\...>`, `mysql>`, `postgres=>`, etc., not shell output redirection).
    let scan_end = trimmed
        .char_indices()
        .nth(80)
        .map_or(trimmed.len(), |(i, _)| i);
    let head = &trimmed[..scan_end];

    // Check multi-char prompt endings first, then single-char ones.
    for delim in [
        "=# ",
        "=> ",
        "-> ",
        "\u{276f} ",
        "\u{279c} ",
        "$ ",
        "# ",
        "% ",
        "> ",
    ] {
        if let Some(idx) = head.find(delim) {
            let before = &trimmed[..idx];
            if before.contains(['\'', '"', '|', ';', '&']) {
                continue;
            }
            if delim == "> " && !looks_like_angle_prompt(before) {
                continue;
            }
            // A prompt before `$ `/`# `/`% ` is either bracketed (`[root@host ~]`), has `@` or `:`
            // or `~` or `/`, or is a single token (like `bash-5.1`).
            if matches!(delim, "$ " | "# " | "% ") && !looks_like_shell_prompt(before) {
                continue;
            }
            return trimmed[idx + delim.len()..].trim_start();
        }
    }
    trimmed
}

fn looks_like_command_start(word: &str) -> bool {
    let base = command_basename(word);
    let lower = base.to_ascii_lowercase();
    if is_env_assignment(word) && !word.ends_with("=#") && !word.ends_with("=>") {
        return true;
    }
    matches!(
        lower.as_str(),
        "sudo"
            | "doas"
            | "env"
            | "nohup"
            | "time"
            | "command"
            | "exec"
            | "nice"
            | "ionice"
            | "timeout"
            | "rm"
            | "dd"
            | "mkfs"
            | "mke2fs"
            | "wipefs"
            | "fdisk"
            | "parted"
            | "gdisk"
            | "sgdisk"
            | "shred"
            | "blkdiscard"
            | "shutdown"
            | "reboot"
            | "poweroff"
            | "halt"
            | "init"
            | "telinit"
            | "systemctl"
            | "kubectl"
            | "terraform"
            | "tofu"
            | "docker"
            | "helm"
            | "iptables"
            | "ip6tables"
            | "ufw"
            | "chmod"
            | "chown"
            | "drop"
            | "truncate"
            | "delete"
            | "echo"
            | "cat"
            | "ls"
            | "cd"
            | "cp"
            | "mv"
            | "sh"
            | "bash"
            | "zsh"
            | "psql"
            | "mysql"
            | "mariadb"
            | "sqlite3"
    ) || lower.starts_with("mkfs.")
}

fn looks_like_shell_prompt(before: &str) -> bool {
    let b = before.trim();
    if b.is_empty() {
        return true;
    }
    if b.starts_with('[') && b.ends_with(']') {
        return true;
    }
    if b.contains('@') || b.contains(':') || b.ends_with('~') {
        return true;
    }
    // Single non-whitespace token (e.g. `bash-5.2`, `prod-web01`).
    !b.contains(char::is_whitespace)
}

fn looks_like_angle_prompt(before: &str) -> bool {
    let b = before.trim();
    if b.is_empty() {
        return true;
    }
    // PowerShell (`PS C:\Users\ops`), cmd (`C:\Users\ops`), DB/REPL prompts (`mysql`, `mariadb`,
    // `sqlite`, `postgres`, `redis`), or single-token prompt (`prod>`).
    if b.starts_with("PS ") || b.contains(":\\") {
        return true;
    }
    if b.ends_with('=') || b.ends_with('-') {
        return true;
    }
    !b.contains(char::is_whitespace)
}

/// Whether the live Production pane set grew beyond what was shown in a confirmation dialog.
/// Shrinking or staying identical is allowed; any newly introduced Production pane fails closed.
pub fn prod_set_expanded(shown_prod: &[PaneId], live_prod: &[PaneId]) -> bool {
    live_prod.iter().any(|p| !shown_prod.contains(p))
}

/// Whether the active broadcast expanded while a pre-Enter firewall confirmation dialog was open.
/// Returns `true` if broadcast started after the dialog opened, or if any receiver is now in the
/// active broadcast that was not in `expected_targets` when the user was asked.
pub fn broadcast_targets_expanded(
    was_broadcasting: bool,
    expected_targets: &[PaneId],
    now_broadcasting: bool,
    current_targets: &[PaneId],
) -> bool {
    if !was_broadcasting {
        return now_broadcasting;
    }
    now_broadcasting
        && current_targets
            .iter()
            .any(|p| !expected_targets.contains(p))
}

/// Inspect a single command line (possibly with prompt prefix, pipes, `&&`, `||`, `;`).
pub fn inspect_command(raw: &str, custom_rules: &[String]) -> Option<FirewallHit> {
    inspect_command_depth(raw, custom_rules, 0)
}

/// Inspect every text of one screen read (`InputRead::candidates`): a hit in any of them blocks,
/// so a line that was joined to the rows above it (output ending in a backslash) can never make
/// the check look at LESS than the cursor's own line. Returns the text that hit.
pub fn inspect_candidates(
    candidates: &[String],
    custom_rules: &[String],
) -> Option<(String, FirewallHit)> {
    for c in candidates {
        if let Some(h) = inspect_command(c, custom_rules) {
            return Some((c.clone(), h));
        }
        // A prompt prefix on a joined row ("> " of a continuation line) is not part of the
        // command: the same text with every row's prefix stripped.
        if c.contains('\n') {
            let bare = c
                .split('\n')
                .map(strip_prompt_prefix)
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(h) = inspect_command(&bare, custom_rules) {
                return Some((c.clone(), h));
            }
        }
    }
    None
}

/// What the firewall says to one screen read of the command being typed (`None` when nothing
/// could be read): the text that hit and the hit.
pub fn firewall_check(
    read: Option<&crate::shell_state::InputRead>,
    custom_rules: &[String],
) -> Option<(String, FirewallHit)> {
    inspect_candidates(&read?.candidates, custom_rules)
}

/// Inspect multi-line text (paste, quick command, toolbar `SendText`, AI Run).
pub fn inspect_multiline(text: &str, custom_rules: &[String]) -> Option<FirewallHit> {
    // Check full text first for fork bombs or multi-line SQL statements.
    if let Some(hit) = check_fork_bomb(text) {
        return Some(hit);
    }
    // A backslash before a line break continues the command: `rm \<nl>-rf /` is one command.
    let joined = text.replace("\\\r\n", "").replace("\\\n", "");
    if joined != text
        && let Some(hit) = inspect_command(joined.trim(), custom_rules)
    {
        return Some(hit);
    }
    for line in text.split(['\n', '\r']) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(hit) = inspect_command_depth(trimmed, custom_rules, 0) {
            return Some(hit);
        }
    }
    // Also inspect collapsed multi-line SQL (e.g. `DELETE FROM users\n;` or `DELETE FROM users\r;`).
    let collapsed = text
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.contains(' ') {
        for seg in split_segments(&collapsed) {
            if let Some(hit) = check_sql(&seg) {
                return Some(hit);
            }
        }
    }
    None
}

fn inspect_command_depth(raw: &str, custom_rules: &[String], depth: usize) -> Option<FirewallHit> {
    let stripped = strip_prompt_prefix(raw);
    if stripped.is_empty() {
        return None;
    }
    if let Some(hit) = inspect_text(stripped, custom_rules, depth) {
        return Some(hit);
    }
    // A leading `>` or `$` can be a redirection, not a prompt (`> /tmp/x rm -rf /`): look at the
    // whole text too.
    let whole = raw.trim();
    if whole != stripped {
        return inspect_text(whole, &[], depth);
    }
    None
}

/// Inspect a command line that may be nested inside another one (`sh -c`, `$( )`, `env -S`).
/// Past `MAX_SUBSHELL_DEPTH` the text is not parsed any more: it is refused when it still names a
/// guarded command (see `names_guarded_command`) and let through otherwise, so plain nested
/// quoting of safe commands is not flagged.
fn inspect_nested(
    inner: &str,
    custom_rules: &[String],
    depth: usize,
    raw_seg: &str,
) -> Option<FirewallHit> {
    if depth < MAX_SUBSHELL_DEPTH {
        return inspect_command_depth(inner, custom_rules, depth + 1);
    }
    names_guarded_command(inner).then(|| {
        hit(
            "nested_too_deep",
            "Nested too deeply to check, and it names a command the firewall guards",
            raw_seg,
        )
    })
}

/// Whether any word of `text` is a command (or SQL verb) that one of the firewall rules guards.
fn names_guarded_command(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .map(|w| w.to_ascii_lowercase())
        .any(|w| {
            w.starts_with("mkfs.")
                || w == "--no-preserve-root"
                || matches!(
                    w.as_str(),
                    "rm" | "mkfs"
                        | "mke2fs"
                        | "dd"
                        | "wipefs"
                        | "fdisk"
                        | "parted"
                        | "gdisk"
                        | "sgdisk"
                        | "shred"
                        | "blkdiscard"
                        | "shutdown"
                        | "reboot"
                        | "poweroff"
                        | "halt"
                        | "init"
                        | "telinit"
                        | "systemctl"
                        | "kubectl"
                        | "terraform"
                        | "tofu"
                        | "docker"
                        | "helm"
                        | "iptables"
                        | "ip6tables"
                        | "ufw"
                        | "chmod"
                        | "chown"
                        | "drop"
                        | "truncate"
                        | "delete"
                )
        })
}

fn inspect_text(stripped: &str, custom_rules: &[String], depth: usize) -> Option<FirewallHit> {
    if let Some(hit) = check_fork_bomb(stripped) {
        return Some(hit);
    }
    for seg in split_segments(stripped) {
        let seg_trimmed = seg.trim();
        if !seg_trimmed.is_empty()
            && let Some(hit) = check_sql(seg_trimmed)
        {
            return Some(hit);
        }
    }
    // `$(...)` and backticks inside double quotes still run.
    for inner in quoted_substitutions(stripped) {
        if let Some(hit) = inspect_nested(&inner, custom_rules, depth, stripped) {
            return Some(hit);
        }
    }
    for seg in split_commands(stripped) {
        let seg_trimmed = seg.trim();
        if seg_trimmed.is_empty() {
            continue;
        }
        let tokens = tokenize(seg_trimmed);
        if tokens.is_empty() {
            continue;
        }
        let mut payloads = Vec::new();
        let cmd_tokens = strip_leading(&tokens, &mut payloads);
        for payload in &payloads {
            if let Some(hit) = inspect_nested(payload, custom_rules, depth, seg_trimmed) {
                return Some(hit);
            }
        }
        if cmd_tokens.is_empty() {
            continue;
        }
        if let Some(hit) = check_command_tokens(cmd_tokens, seg_trimmed, custom_rules, depth) {
            return Some(hit);
        }
    }
    check_custom_rules(stripped, custom_rules)
}

/// Split a shell line on unquoted `;`, `&&`, `||`, `|`, and `\n`.
fn split_segments(line: &str) -> Vec<String> {
    split_segments_with(line, false)
}

/// Like `split_segments`, plus the separators that only matter when the text runs as shell
/// commands: a lone `&` (not a redirection such as `2>&1` or `&>`), `(`, `)` and backticks.
/// SQL is checked on the plain split, where `(` and `&` are ordinary text.
fn split_commands(line: &str) -> Vec<String> {
    split_segments_with(line, true)
}

fn split_segments_with(line: &str, shell: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    // Inside `$'...'`: a backslash escapes any character, including the closing quote.
    let mut in_ansi = false;
    // The previous character was an unescaped, unquoted `<` or `>`: a following `&` belongs to
    // the redirection (`2>&1`) and does not end the command.
    let mut after_redir = false;
    while let Some(c) = chars.next() {
        if in_ansi {
            cur.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == '\'' {
                in_ansi = false;
            }
            continue;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            cur.push(c);
            continue;
        }
        if in_double {
            if c == '\\' {
                cur.push(c);
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
                continue;
            }
            if c == '"' {
                in_double = false;
            }
            cur.push(c);
            continue;
        }
        let was_redir = std::mem::replace(&mut after_redir, false);
        match c {
            '\\' => {
                cur.push(c);
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            '\'' => {
                in_single = true;
                cur.push(c);
            }
            '"' => {
                in_double = true;
                cur.push(c);
            }
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                in_ansi = true;
                cur.push_str("$'");
            }
            '>' | '<' => {
                cur.push(c);
                after_redir = true;
            }
            ';' | '\n' => {
                out.push(std::mem::take(&mut cur));
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                out.push(std::mem::take(&mut cur));
            }
            '&' if shell && !was_redir && chars.peek() != Some(&'>') => {
                out.push(std::mem::take(&mut cur));
            }
            '(' | ')' | '`' if shell => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Index of the `)` that closes a `$(` whose contents start at `start`, or `chars.len()` when it
/// never closes. Quotes, `$'...'` strings, escapes and nested `$(` inside double quotes are
/// respected, so a `)` in a string does not end the substitution early.
fn substitution_end(chars: &[char], start: usize) -> usize {
    let (mut j, mut nest) = (start, 1usize);
    let (mut in_single, mut in_double, mut in_ansi) = (false, false, false);
    while j < chars.len() {
        let c = chars[j];
        if in_ansi {
            if c == '\\' {
                j += 1;
            } else if c == '\'' {
                in_ansi = false;
            }
        } else if in_single {
            in_single = c != '\'';
        } else if c == '\\' {
            j += 1;
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '$' && chars.get(j + 1) == Some(&'(') {
                j = substitution_end(chars, j + 2);
            }
        } else if c == '\'' {
            in_single = true;
        } else if c == '"' {
            in_double = true;
        } else if c == '$' && chars.get(j + 1) == Some(&'\'') {
            in_ansi = true;
            j += 1;
        } else if c == '(' {
            nest += 1;
        } else if c == ')' {
            nest -= 1;
            if nest == 0 {
                return j;
            }
        }
        j += 1;
    }
    chars.len()
}

/// The texts of `$(...)` and backtick substitutions that sit inside double quotes (outside
/// quotes the segment split already separates them; inside single quotes they are plain text).
fn quoted_substitutions(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let (mut i, mut in_single, mut in_double, mut in_ansi) = (0, false, false, false);
    while i < chars.len() {
        let c = chars[i];
        if in_ansi {
            if c == '\\' {
                i += 1;
            } else if c == '\'' {
                in_ansi = false;
            }
        } else if in_single {
            in_single = c != '\'';
        } else if c == '\\' {
            i += 1;
        } else if c == '\'' && !in_double {
            in_single = true;
        } else if c == '$' && !in_double && chars.get(i + 1) == Some(&'\'') {
            in_ansi = true;
            i += 1;
        } else if c == '"' {
            in_double = !in_double;
        } else if in_double && c == '`' {
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && chars[j] != '`' {
                if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            out.push(chars[start..j.min(chars.len())].iter().collect());
            i = j;
        } else if in_double && c == '$' && chars.get(i + 1) == Some(&'(') {
            let start = i + 2;
            let end = substitution_end(&chars, start);
            out.push(chars[start..end.min(chars.len())].iter().collect());
            i = end;
        }
        i += 1;
    }
    out
}

/// Drop leading shell keywords and grouping words, so the command after `then`, `do`, `else`,
/// `!`, `{` and the like is the one that gets checked. `function NAME` and `coproc [NAME]` only
/// introduce a command and are dropped too.
fn strip_keywords(mut tokens: &[String]) -> &[String] {
    while let Some(first) = tokens.first() {
        match first.as_str() {
            "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "{" | "}" => {
                tokens = &tokens[1..];
            }
            "function" => {
                // `function NAME { ... }`
                tokens = tokens.get(2..).unwrap_or(&[]);
            }
            "coproc" => {
                // `coproc NAME { ... }` or `coproc command args`
                tokens = if tokens.get(2).is_some_and(|t| t == "{") {
                    &tokens[2..]
                } else {
                    &tokens[1..]
                };
            }
            _ => break,
        }
    }
    tokens
}

/// How many words a leading redirection takes (`>file`, `2>&1`: one; `>`, `2>>`, `<<<`, then the
/// target: two), or `None` when the word is not a redirection.
fn redirection_words(tok: &str) -> Option<usize> {
    let t = tok.trim_start_matches(|c: char| c.is_ascii_digit());
    let t = t
        .strip_prefix('&')
        .filter(|r| r.starts_with('>'))
        .unwrap_or(t);
    if !t.starts_with(['<', '>']) {
        return None;
    }
    let rest = t.trim_start_matches(['<', '>', '&', '|']);
    Some(if rest.is_empty() { 2 } else { 1 })
}

/// Drop redirections that come before the command (`>/tmp/x rm -rf /`).
fn strip_redirections(mut tokens: &[String]) -> &[String] {
    while let Some(n) = tokens.first().and_then(|t| redirection_words(t)) {
        tokens = tokens.get(n..).unwrap_or(&[]);
    }
    tokens
}

/// Everything that can stand in front of the command word: redirections, keywords, `VAR=val` and
/// wrapper commands, in any order. Texts that a wrapper runs as a command line (`env -S`) go to
/// `payloads`.
fn strip_leading<'a>(mut tokens: &'a [String], payloads: &mut Vec<String>) -> &'a [String] {
    loop {
        let before = tokens.len();
        tokens = strip_redirections(tokens);
        tokens = strip_keywords(tokens);
        tokens = strip_wrappers(tokens, payloads);
        if tokens.len() == before {
            return tokens;
        }
    }
}

/// Whether a shell argument is a short-option cluster that includes `c` (`-c`, `-lc`, `-ec`).
fn is_shell_command_flag(arg: &str) -> bool {
    arg.strip_prefix('-').is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()) && rest.contains('c')
    })
}

/// Read up to `max` digits of `radix` from the front of `chars`.
fn take_digits(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    radix: u32,
    max: usize,
) -> Option<u32> {
    let mut value = None;
    for _ in 0..max {
        let Some(d) = chars.peek().and_then(|c| c.to_digit(radix)) else {
            break;
        };
        chars.next();
        value = Some(value.unwrap_or(0) * radix + d);
    }
    value
}

/// Decode one backslash escape of a `$'...'` string (the backslash is already consumed).
fn push_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, cur: &mut String) {
    let Some(&c) = chars.peek() else {
        cur.push('\\');
        return;
    };
    let simple = match c {
        'n' => Some('\n'),
        't' => Some('\t'),
        'r' => Some('\r'),
        'a' => Some('\u{7}'),
        'b' => Some('\u{8}'),
        'e' | 'E' => Some('\u{1b}'),
        'f' => Some('\u{c}'),
        'v' => Some('\u{b}'),
        '\\' | '\'' | '"' | '?' => Some(c),
        _ => None,
    };
    if let Some(s) = simple {
        chars.next();
        cur.push(s);
        return;
    }
    let decoded = match c {
        'x' => {
            chars.next();
            take_digits(chars, 16, 2)
        }
        'u' => {
            chars.next();
            take_digits(chars, 16, 4)
        }
        'U' => {
            chars.next();
            take_digits(chars, 16, 8)
        }
        '0'..='7' => take_digits(chars, 8, 3),
        'c' => {
            chars.next();
            chars.next();
            return;
        }
        _ => {
            cur.push('\\');
            return;
        }
    };
    if let Some(ch) = decoded.and_then(char::from_u32) {
        cur.push(ch);
    }
}

/// Tokenize one command segment, unquoting single/double quotes, `$'...'` strings and backslash
/// escapes.
fn tokenize(seg: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_ansi = false;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        if in_ansi {
            if c == '\'' {
                in_ansi = false;
            } else if c == '\\' {
                push_ansi_escape(&mut chars, &mut cur);
            } else {
                cur.push(c);
            }
            have = true;
            continue;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            have = true;
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                // A backslash before a newline is a line continuation: it vanishes.
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    cur.push(next);
                }
            } else {
                cur.push(c);
            }
            have = true;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                have = true;
            }
            '"' => {
                in_double = true;
                have = true;
            }
            // `$'...'` and `$"..."`: the dollar sign is part of the quote, not of the word.
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                in_ansi = true;
                have = true;
            }
            '$' if chars.peek() == Some(&'"') => {
                chars.next();
                in_double = true;
                have = true;
            }
            '\\' => {
                match chars.next() {
                    // A line continuation vanishes: the word goes on after it.
                    Some('\n') | None => {}
                    Some(next) => {
                        cur.push(next);
                        have = true;
                    }
                }
            }
            c if c.is_whitespace() => {
                if have {
                    tokens.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                cur.push(c);
                have = true;
            }
        }
    }
    if have {
        tokens.push(cur);
    }
    tokens
}

fn command_basename(cmd: &str) -> &str {
    let base = cmd.rsplit(['/', '\\']).next().unwrap_or(cmd);
    base.strip_suffix(".exe").unwrap_or(base)
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// Strip leading `VAR=val`, `sudo`, `doas`, `env`, `nohup`, `time`, `command`, `exec`, `nice`,
/// `ionice`, and `timeout` wrappers so destructive commands underneath are still caught.
fn strip_wrappers<'a>(mut tokens: &'a [String], payloads: &mut Vec<String>) -> &'a [String] {
    loop {
        while let Some(first) = tokens.first() {
            if is_env_assignment(first) {
                tokens = &tokens[1..];
            } else {
                break;
            }
        }
        let Some(first) = tokens.first() else {
            return tokens;
        };
        let cmd = command_basename(first);
        match cmd {
            "sudo" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(
                        arg.as_str(),
                        "-u" | "-g" | "-h" | "-p" | "-r" | "-t" | "-C" | "-T" | "-D" | "-R" | "-U"
                    ) {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "doas" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(arg.as_str(), "-u" | "-C") {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "env" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(arg.as_str(), "-S" | "--split-string") {
                        // The argument is split into a command line and run.
                        payloads.extend(tokens.get(1).cloned());
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if let Some(p) = arg
                        .strip_prefix("--split-string=")
                        .or_else(|| arg.strip_prefix("-S"))
                    {
                        payloads.push(p.to_string());
                        tokens = &tokens[1..];
                    } else if matches!(arg.as_str(), "-u" | "-C") {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') || is_env_assignment(arg) {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            // `busybox APPLET args`: the applet is the command.
            "busybox" => tokens = &tokens[1..],
            "xargs" | "stdbuf" => {
                let value_flags: &[&str] = if cmd == "xargs" {
                    &["-a", "-d", "-E", "-I", "-L", "-n", "-P", "-s"]
                } else {
                    &["-i", "-o", "-e"]
                };
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if value_flags.contains(&arg.as_str()) {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "flock" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(arg.as_str(), "-c" | "--command") {
                        payloads.extend(tokens.get(1).cloned());
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if matches!(
                        arg.as_str(),
                        "-w" | "-E" | "--timeout" | "--conflict-exit-code"
                    ) {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') && arg.len() > 1 {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
                // The lock file (or descriptor), then the command or `-c "command line"`.
                tokens = tokens.get(1..).unwrap_or(&[]);
                if tokens
                    .first()
                    .is_some_and(|a| matches!(a.as_str(), "-c" | "--command"))
                {
                    payloads.extend(tokens.get(1).cloned());
                    tokens = &[];
                }
            }
            "nohup" | "time" | "exec" | "setsid" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "command" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if arg == "-n" {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "ionice" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(arg.as_str(), "-c" | "-n") {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
            }
            "timeout" => {
                tokens = &tokens[1..];
                while let Some(arg) = tokens.first() {
                    if arg == "--" {
                        tokens = &tokens[1..];
                        break;
                    }
                    if matches!(arg.as_str(), "-k" | "-s") {
                        tokens = tokens.get(2..).unwrap_or(&[]);
                    } else if arg.starts_with('-') {
                        tokens = &tokens[1..];
                    } else {
                        break;
                    }
                }
                // Drop the duration argument itself if present.
                if !tokens.is_empty() {
                    tokens = &tokens[1..];
                }
            }
            _ => return tokens,
        }
    }
}

fn check_command_tokens(
    tokens: &[String],
    raw_seg: &str,
    custom_rules: &[String],
    depth: usize,
) -> Option<FirewallHit> {
    let cmd = command_basename(&tokens[0]);
    let cmd_lower = cmd.to_ascii_lowercase();
    let args = &tokens[1..];

    // Inspect inline shell invocations (`sh -c "..."`, `bash -c "..."`, `zsh -c "..."`).
    if matches!(
        cmd_lower.as_str(),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" | "mksh" | "fish" | "csh" | "tcsh" | "su"
    ) {
        let inner = args.iter().enumerate().find_map(|(i, a)| {
            if is_shell_command_flag(a) {
                args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix("--command=")
            }
        });
        if let Some(inner) = inner
            && let Some(hit) = inspect_nested(inner, custom_rules, depth, raw_seg)
        {
            return Some(hit);
        }
    }

    // Inspect SQL passed to CLI DB clients (`psql -c "..."`, `mysql -e "..."`, `sqlite3 db "..."`).
    if matches!(cmd_lower.as_str(), "psql" | "mysql" | "mariadb" | "sqlite3") {
        for arg in args {
            if let Some(hit) = check_sql(arg) {
                return Some(hit);
            }
        }
    }

    // 1. Destructive rm
    if cmd_lower == "rm"
        && let Some(hit) = check_rm(args, raw_seg)
    {
        return Some(hit);
    }

    // 2. Disk / filesystem destruction
    if cmd_lower == "mkfs" || cmd_lower.starts_with("mkfs.") || cmd_lower == "mke2fs" {
        return Some(hit("mkfs", "Formats a filesystem (mkfs)", raw_seg));
    }
    if cmd_lower == "dd"
        && args
            .iter()
            .any(|a| a.to_ascii_lowercase().starts_with("of=/dev/"))
    {
        return Some(hit(
            "dd_dev",
            "Writes raw bytes directly to a block device (dd of=/dev/...)",
            raw_seg,
        ));
    }
    if matches!(
        cmd_lower.as_str(),
        "wipefs" | "fdisk" | "parted" | "gdisk" | "sgdisk" | "shred" | "blkdiscard"
    ) {
        return Some(hit(
            "disk_wipe",
            &format!("Modifies or erases disks/files ({cmd})"),
            raw_seg,
        ));
    }

    // 3. Host power / reboot
    if matches!(
        cmd_lower.as_str(),
        "shutdown" | "reboot" | "poweroff" | "halt"
    ) {
        return Some(hit(
            "host_power",
            &format!("Shuts down or reboots the host ({cmd})"),
            raw_seg,
        ));
    }
    if matches!(cmd_lower.as_str(), "init" | "telinit")
        && args
            .first()
            .is_some_and(|a| matches!(a.as_str(), "0" | "6"))
    {
        return Some(hit(
            "host_power",
            &format!("Changes runlevel to halt/reboot ({cmd} {})", args[0]),
            raw_seg,
        ));
    }
    if cmd_lower == "systemctl" {
        let sub = first_positional(args, &["-H", "--host", "-M", "--machine"]);
        if let Some(sub) = sub
            && matches!(
                sub.to_ascii_lowercase().as_str(),
                "poweroff" | "reboot" | "halt" | "kexec"
            )
        {
            return Some(hit(
                "host_power",
                &format!("Shuts down or reboots the host (systemctl {sub})"),
                raw_seg,
            ));
        }
    }

    // 4. Kubernetes / Terraform / Docker / Helm
    if cmd_lower == "kubectl"
        && let Some(hit) = check_kubectl(args, raw_seg)
    {
        return Some(hit);
    }
    if matches!(cmd_lower.as_str(), "terraform" | "tofu") && args.iter().any(|a| a == "destroy") {
        return Some(hit(
            "terraform_destroy",
            &format!("Destroys infrastructure ({cmd} destroy)"),
            raw_seg,
        ));
    }
    if cmd_lower == "docker" && check_docker_prune_all(args) {
        return Some(hit(
            "docker_prune",
            "Removes all unused Docker images, containers, and networks (docker system prune -a)",
            raw_seg,
        ));
    }
    if cmd_lower == "helm" {
        let sub = first_positional(
            args,
            &["-n", "--namespace", "--kube-context", "--kubeconfig"],
        );
        if sub.is_some_and(|s| matches!(s, "uninstall" | "delete" | "del" | "un")) {
            return Some(hit(
                "helm_uninstall",
                "Uninstalls a Helm release (helm uninstall)",
                raw_seg,
            ));
        }
    }

    // 5. Firewall / network lockout
    if matches!(cmd_lower.as_str(), "iptables" | "ip6tables")
        && args.iter().any(|a| a == "-F" || a == "--flush")
    {
        return Some(hit(
            "firewall_flush",
            &format!("Flushes firewall rules ({cmd} -F)"),
            raw_seg,
        ));
    }
    if cmd_lower == "ufw"
        && args
            .first()
            .is_some_and(|a| matches!(a.as_str(), "disable" | "reset"))
    {
        return Some(hit(
            "firewall_disable",
            &format!("Disables or resets firewall (ufw {})", args[0]),
            raw_seg,
        ));
    }

    // 6. Recursive root chmod / chown
    if cmd_lower == "chmod" && check_chmod_root(args) {
        return Some(hit(
            "chmod_root",
            "Recursively sets world-writable permissions on a root/system directory (chmod -R 777)",
            raw_seg,
        ));
    }
    if cmd_lower == "chown" && check_chown_root(args) {
        return Some(hit(
            "chown_root",
            "Recursively changes ownership of a root/system directory (chown -R)",
            raw_seg,
        ));
    }

    None
}

fn check_rm(args: &[String], raw_seg: &str) -> Option<FirewallHit> {
    let mut recursive = false;
    let mut force = false;
    let mut no_preserve_root = false;
    let mut targets = Vec::new();
    let mut after_dd = false;

    for arg in args {
        if !after_dd && arg == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.starts_with("--") {
            match arg.as_str() {
                "--recursive" => recursive = true,
                "--force" => force = true,
                "--no-preserve-root" => no_preserve_root = true,
                _ => {}
            }
            continue;
        }
        if !after_dd && arg.starts_with('-') && arg.len() > 1 {
            for ch in arg[1..].chars() {
                match ch {
                    'r' | 'R' => recursive = true,
                    'f' => force = true,
                    _ => {}
                }
            }
            continue;
        }
        targets.push(arg.as_str());
    }

    if no_preserve_root {
        return Some(hit(
            "rm_destructive",
            "Destructive recursive removal (--no-preserve-root)",
            raw_seg,
        ));
    }
    if !(recursive && force) {
        return None;
    }
    for target in targets {
        if is_dangerous_rm_target(target) {
            return Some(hit(
                "rm_destructive",
                &format!("Destructive recursive force removal (rm -rf {target})"),
                raw_seg,
            ));
        }
    }
    None
}

fn is_dangerous_rm_target(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    // The home directory itself, however it is written: `~/`, `$HOME/`, `${HOME}/*`.
    for home in ["~", "$HOME", "${HOME}"] {
        if let Some(rest) = raw.strip_prefix(home)
            && (rest.is_empty() || rest.starts_with('/'))
            && matches!(rest.trim_matches('/'), "" | "*" | ".*" | ".")
        {
            return true;
        }
    }
    if matches!(
        raw,
        "/" | "/*"
            | "/."
            | "/.*"
            | "~"
            | "~/"
            | "~/*"
            | "$HOME"
            | "${HOME}"
            | "."
            | "./"
            | "./*"
            | ".."
            | "../"
            | "../*"
            | "*"
    ) {
        return true;
    }
    // Collapse repeated slashes: `///`, `//etc`, `/etc/` -> `/etc`.
    let mut norm = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for c in raw.chars() {
        if c == '/' {
            if !prev_slash {
                norm.push('/');
            }
            prev_slash = true;
        } else {
            prev_slash = false;
            norm.push(c);
        }
    }
    let trimmed = norm.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/." || trimmed == "/*" {
        return true;
    }
    const SYSTEM_DIRS: &[&str] = &[
        "/etc", "/usr", "/var", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/dev", "/proc",
        "/sys", "/root", "/home", "/opt", "/srv",
    ];
    for dir in SYSTEM_DIRS {
        if trimmed == *dir || trimmed == format!("{dir}/*") {
            return true;
        }
    }
    false
}

fn check_kubectl(args: &[String], raw_seg: &str) -> Option<FirewallHit> {
    let mut i = 0;
    let mut sub_idx = None;
    while i < args.len() {
        let a = args[i].as_str();
        if matches!(
            a,
            "-n" | "--namespace" | "--context" | "--kubeconfig" | "--cluster" | "--user"
        ) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        sub_idx = Some(i);
        break;
    }
    let sub_idx = sub_idx?;
    if args[sub_idx] != "delete" {
        return None;
    }
    let rest = &args[sub_idx + 1..];
    for a in rest {
        if matches!(a.as_str(), "--all" | "--all-namespaces" | "-A") {
            return Some(hit(
                "kubectl_delete",
                &format!("Bulk Kubernetes deletion (kubectl delete ... {a})"),
                raw_seg,
            ));
        }
    }
    let resource = first_positional(
        rest,
        &["-n", "--namespace", "-f", "--filename", "-l", "--selector"],
    );
    if let Some(res) = resource {
        let r = res.to_ascii_lowercase();
        let kind = r.split('/').next().unwrap_or(&r);
        if matches!(kind, "namespace" | "namespaces" | "ns" | "all") {
            return Some(hit(
                "kubectl_delete",
                &format!("Deletes Kubernetes {kind} (kubectl delete {res})"),
                raw_seg,
            ));
        }
    }
    None
}

fn check_docker_prune_all(args: &[String]) -> bool {
    let mut saw_system = false;
    let mut saw_prune = false;
    let mut saw_all = false;
    for a in args {
        match a.as_str() {
            "system" => saw_system = true,
            "prune" if saw_system => saw_prune = true,
            "--all" => saw_all = true,
            s if s.starts_with('-') && !s.starts_with("--") && s[1..].contains('a') => {
                saw_all = true;
            }
            _ => {}
        }
    }
    saw_system && saw_prune && saw_all
}

fn check_chmod_root(args: &[String]) -> bool {
    let mut recursive = false;
    let mut positionals = Vec::new();
    let mut after_dd = false;
    for a in args {
        if !after_dd && a == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && a.starts_with("--") {
            if a == "--recursive" {
                recursive = true;
            }
            continue;
        }
        if !after_dd && a.starts_with('-') && a.len() > 1 {
            if a[1..].contains('R') {
                recursive = true;
            }
            continue;
        }
        positionals.push(a.as_str());
    }
    if !recursive || positionals.len() < 2 {
        return false;
    }
    let mode = positionals[0];
    let world_writable = matches!(mode, "777" | "0777" | "a+rwx" | "ugo+rwx");
    world_writable && positionals[1..].iter().any(|t| is_root_or_system_dir(t))
}

fn check_chown_root(args: &[String]) -> bool {
    let mut recursive = false;
    let mut positionals = Vec::new();
    let mut after_dd = false;
    for a in args {
        if !after_dd && a == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && a.starts_with("--") {
            if a == "--recursive" {
                recursive = true;
            }
            continue;
        }
        if !after_dd && a.starts_with('-') && a.len() > 1 {
            if a[1..].contains('R') {
                recursive = true;
            }
            continue;
        }
        positionals.push(a.as_str());
    }
    recursive && positionals.len() >= 2 && positionals[1..].iter().any(|t| is_root_or_system_dir(t))
}

fn is_root_or_system_dir(raw: &str) -> bool {
    if raw == "/" || raw == "/*" {
        return true;
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        return true;
    }
    const SYSTEM_DIRS: &[&str] = &[
        "/etc", "/usr", "/var", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/root", "/home",
    ];
    SYSTEM_DIRS
        .iter()
        .any(|d| trimmed == *d || trimmed == format!("{d}/*"))
}

fn first_positional<'a>(args: &'a [String], value_flags: &[&str]) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return args.get(i + 1).map(String::as_str);
        }
        if value_flags.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

/// Match destructive SQL statements (`DROP DATABASE|TABLE|SCHEMA`, `TRUNCATE TABLE`, or
/// `DELETE FROM ...` without `WHERE`) case-insensitively on word boundaries.
fn check_sql(seg: &str) -> Option<FirewallHit> {
    let words: Vec<String> = seg
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_uppercase())
        .collect();
    if words.len() < 2 {
        return None;
    }
    for i in 0..words.len().saturating_sub(1) {
        if words[i] == "DROP" && matches!(words[i + 1].as_str(), "DATABASE" | "TABLE" | "SCHEMA") {
            return Some(hit(
                "sql_drop",
                &format!("Destructive SQL statement (DROP {})", words[i + 1]),
                seg,
            ));
        }
        if words[i] == "TRUNCATE" && words[i + 1] == "TABLE" {
            return Some(hit(
                "sql_truncate",
                "Destructive SQL statement (TRUNCATE TABLE)",
                seg,
            ));
        }
        if words[i] == "DELETE" && words[i + 1] == "FROM" {
            let tail = &words[i + 2..];
            if !tail.is_empty() && !tail.iter().any(|w| w == "WHERE") {
                return Some(hit(
                    "sql_delete_all",
                    "Destructive SQL statement (DELETE FROM without WHERE)",
                    seg,
                ));
            }
        }
    }
    None
}

/// Match classic shell fork bombs (`:(){ :|:& };:` and whitespace/name variants).
fn check_fork_bomb(raw: &str) -> Option<FirewallHit> {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){:|:&};:") {
        return Some(hit("fork_bomb", "Shell fork bomb pattern detected", raw));
    }
    // Generic `fn(){fn|fn&};fn` check.
    if let Some(open) = compact.find("(){")
        && open > 0
        && let Some(close) = compact[open + 3..].find("}")
    {
        let body = &compact[open + 3..open + 3 + close];
        let name_start = compact[..open]
            .rfind([';', '&', '|', '\n'])
            .map_or(0, |i| i + 1);
        let name = &compact[name_start..open];
        if !name.is_empty() && body.contains(&format!("{name}|{name}")) && body.contains('&') {
            return Some(hit("fork_bomb", "Shell fork bomb pattern detected", raw));
        }
    }
    None
}

fn check_custom_rules(stripped: &str, custom_rules: &[String]) -> Option<FirewallHit> {
    if custom_rules.is_empty() {
        return None;
    }
    let hay = stripped.to_ascii_lowercase();
    for rule in custom_rules {
        let needle = rule.trim();
        if needle.is_empty() {
            continue;
        }
        if hay.contains(&needle.to_ascii_lowercase()) {
            return Some(hit(
                "custom_rule",
                &format!("Matched custom Prod Shield rule \"{needle}\""),
                stripped,
            ));
        }
    }
    None
}

fn hit(rule: &'static str, detail: &str, matched_segment: &str) -> FirewallHit {
    FirewallHit {
        rule,
        detail: detail.to_string(),
        matched_segment: matched_segment.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_joined_read_never_hides_the_cursor_line_from_the_firewall() {
        // Output "echo \" above the prompt: the joined text runs echo, the cursor line is rm.
        let joined = "echo \\\n$ rm -rf /".to_string();
        assert!(
            inspect_command(&joined, &[]).is_none(),
            "the joined text alone misses it"
        );
        let candidates = vec![joined, "$ rm -rf /".to_string()];
        let (text, _hit) = inspect_candidates(&candidates, &[]).expect("blocked");
        assert_eq!(text, "$ rm -rf /");
    }

    /// A real screen through the same read the pre-Enter check makes.
    fn screen_verdict(bytes: &[u8]) -> Option<(String, FirewallHit)> {
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::term::{Config, Term};
        use alacritty_terminal::vte::ansi::Processor;
        struct Dims;
        impl Dimensions for Dims {
            fn total_lines(&self) -> usize {
                10
            }
            fn screen_lines(&self) -> usize {
                10
            }
            fn columns(&self) -> usize {
                40
            }
        }
        let mut term = Term::new(Config::default(), &Dims, VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, bytes);
        let read = crate::shell_state::ShellState::default().current_input(&term, 4096);
        firewall_check(read.as_ref(), &[])
    }

    #[test]
    fn a_screen_with_output_ending_in_a_backslash_above_rm_is_blocked() {
        let (text, _) = screen_verdict(b"echo \\\r\n$ rm -rf /").expect("blocked");
        assert_eq!(text, "$ rm -rf /");
    }

    #[test]
    fn a_screen_with_a_continued_command_and_a_blank_row_is_blocked() {
        assert!(screen_verdict(b"rm -rf / \\\r\n").is_some());
    }

    #[test]
    fn a_prompt_prefix_on_a_continued_row_does_not_hide_the_command() {
        assert!(screen_verdict(b"$ rm \\\r\n> -rf /").is_some());
    }

    #[test]
    fn a_pasted_line_continuation_is_one_command() {
        assert!(inspect_multiline("rm \\\n-rf /", &[]).is_some());
        assert!(inspect_multiline("rm \\\r\n-rf /", &[]).is_some());
        assert!(inspect_multiline("ls \\\n-la", &[]).is_none());
    }

    #[test]
    fn a_line_continuation_does_not_hide_a_flag_from_the_rule() {
        assert!(inspect_command("rm \\\n-rf /", &[]).is_some());
        assert!(inspect_command("$ rm \\\n  -rf /", &[]).is_some());
    }

    #[test]
    fn the_firewall_is_limited_only_on_a_production_pane_without_prompt_marks() {
        assert!(firewall_limited(true, true, false));
        assert!(!firewall_limited(true, true, true), "marks seen");
        assert!(
            !firewall_limited(true, false, false),
            "firewall off: nothing to limit"
        );
        assert!(!firewall_limited(false, true, false), "not Production");
        assert_eq!(
            limited_badge(Some("PROD".into())).as_deref(),
            Some("PROD limited")
        );
        assert_eq!(limited_badge(None), None);
    }

    #[test]
    fn settings_defaults_and_round_trips() {
        let mut s = AppSettings::default();
        assert!(firewall_enabled(&s));
        assert!(custom_rules(&s).is_empty());
        assert_eq!(broadcast_guard(&s), BroadcastGuardMode::Confirm);
        assert!(sftp_lock_enabled(&s));

        set_firewall_enabled(&mut s, false);
        assert!(!firewall_enabled(&s));
        set_firewall_enabled(&mut s, true);
        assert!(!s.extra.contains_key(FIREWALL_KEY));

        set_broadcast_guard(&mut s, BroadcastGuardMode::Block);
        assert_eq!(broadcast_guard(&s), BroadcastGuardMode::Block);
        set_broadcast_guard(&mut s, BroadcastGuardMode::Off);
        assert_eq!(broadcast_guard(&s), BroadcastGuardMode::Off);
        set_broadcast_guard(&mut s, BroadcastGuardMode::Confirm);
        assert!(!s.extra.contains_key(BROADCAST_GUARD_KEY));

        set_sftp_lock_enabled(&mut s, false);
        assert!(!sftp_lock_enabled(&s));
        set_sftp_lock_enabled(&mut s, true);
        assert!(!s.extra.contains_key(SFTP_LOCK_KEY));

        let parsed = parse_custom_rules_input("redis-cli flushall, dropdb , \n").unwrap();
        assert_eq!(parsed, vec!["redis-cli flushall", "dropdb"]);
        set_custom_rules(&mut s, parsed.clone());
        assert_eq!(custom_rules(&s), parsed);
        assert_eq!(
            format_custom_rules_input(&parsed),
            "redis-cli flushall, dropdb"
        );
        set_custom_rules(&mut s, Vec::new());
        assert!(!s.extra.contains_key(CUSTOM_RULES_KEY));
    }

    #[test]
    fn custom_rule_input_validation_enforces_bounds() {
        assert!(parse_custom_rules_input("bad\x07rule").is_err());
        let too_long = "x".repeat(MAX_CUSTOM_RULE_CHARS + 1);
        assert!(parse_custom_rules_input(&too_long).is_err());
        let too_many = (0..=MAX_CUSTOM_RULES)
            .map(|i| format!("rule-{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_custom_rules_input(&too_many).is_err());
    }

    #[test]
    fn broadcast_mix_classification_handles_all_cases() {
        let (a, b, c) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        assert_eq!(
            classify_broadcast_mix(&[(a, false), (b, false)]),
            BroadcastMix::NoProd
        );
        assert_eq!(
            classify_broadcast_mix(&[(a, true), (b, true)]),
            BroadcastMix::AllProd { prod_count: 2 }
        );
        assert_eq!(
            classify_broadcast_mix(&[(a, true), (b, false), (c, true)]),
            BroadcastMix::Mixed {
                prod_panes: vec![a, c],
                other_panes: vec![b],
            }
        );
    }

    #[test]
    fn submit_key_detection_covers_enter_numpad_ctrl_m_ctrl_j() {
        assert!(is_submit_key("enter", false, false, false, false));
        assert!(is_submit_key("enter", false, false, true, false));
        assert!(is_submit_key("numpadenter", false, false, false, false));
        assert!(is_submit_key("m", true, false, false, false));
        assert!(is_submit_key("j", true, false, false, false));
        assert!(!is_submit_key("enter", false, true, false, false));
        assert!(!is_submit_key("enter", true, false, false, false));
        assert!(!is_submit_key("m", false, false, false, false));
        assert!(!is_submit_key("m", true, false, true, false));
        assert!(!is_submit_key("enter", false, false, false, true));
    }

    #[test]
    fn prompt_stripping_removes_prompts_without_touching_commands() {
        assert_eq!(strip_prompt_prefix("user@prod:~$ rm -rf /"), "rm -rf /");
        assert_eq!(strip_prompt_prefix("[root@prod ~]# reboot"), "reboot");
        assert_eq!(
            strip_prompt_prefix("PS C:\\Users\\ops> rm -rf /"),
            "rm -rf /"
        );
        assert_eq!(
            strip_prompt_prefix("mysql> DROP DATABASE app;"),
            "DROP DATABASE app;"
        );
        assert_eq!(
            strip_prompt_prefix("postgres=# DROP TABLE users;"),
            "DROP TABLE users;"
        );
        assert_eq!(strip_prompt_prefix("$ sudo poweroff"), "sudo poweroff");
        assert_eq!(strip_prompt_prefix("# shutdown -h now"), "shutdown -h now");
        // Plain command with redirection must NOT be stripped.
        assert_eq!(
            strip_prompt_prefix("echo hello > /tmp/out.txt"),
            "echo hello > /tmp/out.txt"
        );
    }

    #[test]
    fn firewall_catches_high_confidence_destructive_commands() {
        let cases = [
            ("rm -rf /", "rm_destructive"),
            ("sudo rm -rf /*", "rm_destructive"),
            ("doas -u root env FOO=1 nohup rm -fr /etc", "rm_destructive"),
            ("time command /bin/rm -rvf ~", "rm_destructive"),
            ("rm -rf .", "rm_destructive"),
            ("rm -rf *", "rm_destructive"),
            ("rm --recursive --force /var/*", "rm_destructive"),
            ("mkfs.ext4 /dev/sdb1", "mkfs"),
            ("sudo dd if=/dev/zero of=/dev/sda bs=1M", "dd_dev"),
            ("wipefs -a /dev/nvme0n1", "disk_wipe"),
            ("fdisk /dev/sda", "disk_wipe"),
            ("parted /dev/sda", "disk_wipe"),
            ("shred -u secret.key", "disk_wipe"),
            ("shutdown -h now", "host_power"),
            ("sudo reboot", "host_power"),
            ("poweroff", "host_power"),
            ("halt", "host_power"),
            ("init 0", "host_power"),
            ("init 6", "host_power"),
            ("systemctl reboot", "host_power"),
            ("sudo systemctl --now poweroff", "host_power"),
            ("DROP DATABASE prod;", "sql_drop"),
            ("psql -c 'DROP TABLE users;'", "sql_drop"),
            ("mysql -e \"TRUNCATE TABLE sessions\"", "sql_truncate"),
            ("DELETE FROM orders;", "sql_delete_all"),
            ("kubectl delete namespace prod", "kubectl_delete"),
            ("kubectl -n prod delete all --all", "kubectl_delete"),
            ("kubectl delete pods --all", "kubectl_delete"),
            ("terraform destroy -auto-approve", "terraform_destroy"),
            ("docker system prune -af", "docker_prune"),
            ("helm uninstall payments", "helm_uninstall"),
            ("sudo iptables -F", "firewall_flush"),
            ("sudo ufw disable", "firewall_disable"),
            ("chmod -R 777 /", "chmod_root"),
            ("chown -R root:root /etc", "chown_root"),
            (":(){ :|:& };:", "fork_bomb"),
            ("echo ok && sudo rm -rf /", "rm_destructive"),
            ("bash -c \"rm -rf /\"", "rm_destructive"),
        ];
        for (cmd, expected_rule) in cases {
            let hit = inspect_command(cmd, &[])
                .unwrap_or_else(|| panic!("expected firewall hit for `{cmd}`"));
            assert_eq!(hit.rule, expected_rule, "wrong rule for `{cmd}`: {hit:?}");
        }
    }

    #[test]
    fn the_firewall_sees_a_destructive_command_behind_shell_syntax() {
        let must_hit = [
            "sleep 1 & rm -rf /",
            "sleep 1 &rm -rf /",
            "bash -ec \"rm -rf /\"",
            "bash -xc 'rm -rf /'",
            "bash -lec \"rm -rf /\"",
            "sh -c \"rm -rf /\"",
            "zsh -c \"rm -rf /\"",
            "sudo bash -ec \"rm -rf /\"",
            "if true; then rm -rf /; fi",
            "for d in a b; do rm -rf /; done",
            "while true; do rm -rf /; done",
            "true || ! rm -rf /",
            "if false; then echo a; else rm -rf /; fi",
            "if false; then echo a; elif true; then rm -rf /; fi",
            "time rm -rf /",
            "$(rm -rf /)",
            "echo $(rm -rf /)",
            "echo \"$(rm -rf /)\"",
            "`rm -rf /`",
            "echo `rm -rf /`",
            "echo \"`rm -rf /`\"",
            "(rm -rf /)",
            "{ rm -rf /; }",
            "(sleep 1; rm -rf /)",
            "bash -c \"sleep 1 & rm -rf /\"",
            "rm -rf $HOME/",
            "rm -rf ${HOME}/",
            "rm -rf $HOME",
            "rm -rf ~/",
            "rm -rf ~",
            "rm -rf \"$HOME/\"",
            "rm -rf $HOME/*",
            "rm -rf ~/*",
        ];
        let mut missed = Vec::new();
        for cmd in must_hit {
            if inspect_command(cmd, &[]).is_none() {
                missed.push(cmd);
            }
        }
        assert!(missed.is_empty(), "no firewall hit for: {missed:#?}");
    }

    #[test]
    fn the_firewall_does_not_flag_shell_syntax_around_safe_commands() {
        let safe = [
            "echo \"a & b\"",
            "echo 'rm -rf / & x'",
            "echo \"(rm -rf /)\"",
            "echo \"rm -rf /\"",
            "echo 'rm -rf /; fi'",
            "git commit -m \"fix (rm -rf /) docs\"",
            "sleep 1 & ls",
            "ls 2>&1",
            "ls &> /dev/null",
            "ls >&2",
            "if true; then echo hi; fi",
            "for d in a b; do echo $d; done",
            "echo $(date)",
            "echo \"$(date)\"",
            "echo `date`",
            "(cd /tmp && ls)",
            "{ echo a; }",
            "echo {a,b}",
            "bash -ec \"ls -la\"",
            "bash -c 'echo a & b'",
            "sh -c \"sleep 1 & echo done\"",
            "rm -rf $HOME/projects/build",
            "rm -rf ${HOME}/.cache/x",
            "rm -rf ~/projects/build",
            "echo $(rm -rf ./build)",
            "rm -rf ./build && echo done &",
            "INSERT INTO t (a) VALUES (1);",
            "DELETE FROM t WHERE id IN (1, 2);",
        ];
        let mut flagged = Vec::new();
        for cmd in safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd, h.rule));
            }
        }
        assert!(
            flagged.is_empty(),
            "unexpected firewall hit for: {flagged:#?}"
        );
    }

    /// `cmd` as the argument of `bash -c '...'`, `levels` times over.
    fn nested_bash(cmd: &str, levels: usize) -> String {
        let mut s = cmd.to_string();
        for _ in 0..levels {
            s = format!("bash -c '{}'", s.replace('\'', "'\\''"));
        }
        s
    }

    #[test]
    fn the_firewall_sees_a_destructive_command_behind_more_shell_syntax() {
        let mut must_hit: Vec<String> = [
            // Keywords and wrappers in any order.
            "time { rm -rf /; }",
            "time ! rm -rf /",
            "time if true; then rm -rf /; fi",
            "sudo time ! { rm -rf /; }",
            "function f { rm -rf /; }",
            "function f() { rm -rf /; }",
            "coproc rm -rf /",
            "coproc NAME { rm -rf /; }",
            // env -S splits its argument into a command.
            "env -S \"rm -rf /\"",
            "env -S'rm -rf /'",
            "env --split-string=\"rm -rf /\"",
            "env -i -S \"rm -rf /\"",
            // ANSI-C quotes hide separators and spell command names.
            "echo $'\\'' ; rm -rf /",
            "$'rm' -rf /",
            "$'\\x72m' -rf /",
            "echo $'a' && $'rm' -rf $'/'",
            "echo \"$(echo $'\\'' ; rm -rf /)\"",
            // Leading redirections.
            ">/tmp/x rm -rf /",
            "2>/dev/null rm -rf /",
            "> /tmp/x rm -rf /",
            ">> /tmp/x rm -rf /",
            "< /dev/null rm -rf /",
            "2>&1 rm -rf /",
            // More wrappers and inline shells.
            "xargs -n1 rm -rf /",
            "xargs -I{} -P 4 rm -rf /",
            "setsid rm -rf /",
            "setsid -f rm -rf /",
            "stdbuf -oL rm -rf /",
            "stdbuf -o L -e0 rm -rf /",
            "flock /tmp/lock rm -rf /",
            "flock -w 5 /tmp/lock rm -rf /",
            "busybox rm -rf /",
            "busybox sh -c \"rm -rf /\"",
            "fish -c \"rm -rf /\"",
            "csh -c \"rm -rf /\"",
            "tcsh -c \"rm -rf /\"",
            "mksh -c \"rm -rf /\"",
            "ksh -c \"rm -rf /\"",
            "ash -c \"rm -rf /\"",
            "su -c \"rm -rf /\"",
            "su -c \"rm -rf /\" root",
            "su -l root -c \"rm -rf /\"",
            "su - root -c \"rm -rf /\"",
            "su --command=\"rm -rf /\" root",
            // Escaped redirection character is not a redirection.
            "echo \\>& rm -rf /",
            "echo \\<& rm -rf /",
            // Separators.
            "sleep 1 |& rm -rf /",
            "ls >&2 & rm -rf /",
            "ls 2>&1 & rm -rf /",
            "echo \"$(rm -rf /",
            "echo $(rm -rf /",
            // The `$(` scanner knows about quotes.
            "echo \"$(echo ')' ; rm -rf /)\"",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // Nesting past the inspection depth fails closed when a guarded command is in there.
        must_hit.push(nested_bash("rm -rf /", 2));
        must_hit.push(nested_bash("rm -rf /", 6));
        must_hit.push(
            "echo \"$(echo \"$(echo \"$(echo \"$(echo \"$(rm -rf /)\")\")\")\")\")".to_string(),
        );
        let mut missed = Vec::new();
        for cmd in &must_hit {
            if inspect_command(cmd, &[]).is_none() {
                missed.push(cmd.as_str());
            }
        }
        assert!(missed.is_empty(), "no firewall hit for: {missed:#?}");
    }

    #[test]
    fn the_firewall_does_not_flag_more_shell_syntax_around_safe_commands() {
        let mut safe: Vec<String> = [
            "echo '$(rm -rf /)'",
            "echo \"\\$(rm -rf /)\"",
            "echo \\`rm -rf /\\`",
            "echo \"\\`rm -rf /\\`\"",
            "echo $'a;b'",
            "echo $'it\\'s & ok'",
            "echo $'rm -rf /'",
            "echo \\> & ls",
            "echo hi > /tmp/x",
            "cat < /tmp/x",
            ">/tmp/x echo hi",
            "2>/dev/null ls -la",
            "time ls",
            "time { ls; }",
            "function f { ls; }",
            "coproc ls",
            "env -S \"ls -la\"",
            "env FOO=1 ls",
            "xargs -n1 echo",
            "xargs rm -rf",
            "setsid ls",
            "stdbuf -oL ls",
            "flock /tmp/lock ls",
            "busybox ls",
            "fish -c \"ls\"",
            "su - deploy -c \"ls\"",
            "su - deploy",
            "ksh -c 'echo a & b'",
            "echo \"$(echo ')' ; echo ok)\"",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        safe.push(nested_bash("ls -la", 6));
        safe.push(nested_bash("echo hi && sleep 1", 6));
        let mut flagged = Vec::new();
        for cmd in &safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd.as_str(), h.rule));
            }
        }
        assert!(
            flagged.is_empty(),
            "unexpected firewall hit for: {flagged:#?}"
        );
    }

    #[test]
    fn the_firewall_sees_a_command_behind_ansi_c_control_escapes_fd_redirections_and_option_values()
    {
        let must_hit = [
            // `\c` in `$'..'` never swallows the closing quote.
            "X=$'\\c' rm -rf /",
            "FOO=$'\\c' shutdown now",
            // Named-descriptor redirections.
            "{fd}>f rm -rf /",
            "{fd}<f rm -rf /",
            "{my_fd}>>f rm -rf /",
            "{fd}>&2 rm -rf /",
            // Wrapper options that take a separate value.
            "/usr/bin/time -f %e rm -rf /",
            "time -o out rm -rf /",
            "time --format %e rm -rf /",
            "time -p rm -rf /",
            "exec -a name rm -rf /",
            "xargs --max-procs 4 rm -rf /",
            "xargs -P 4 rm -rf /",
            "xargs --max-args=1 rm -rf /",
            "xargs --max-args 1 rm -rf /",
            "xargs --arg-file list rm -rf /",
            "xargs -0 rm -rf /",
            "timeout --signal KILL 5 rm -rf /",
            "timeout --signal=KILL 5 rm -rf /",
            "timeout --kill-after 5 10 rm -rf /",
            "nice --adjustment 5 rm -rf /",
            "nice --adjustment=5 rm -rf /",
            "ionice --class 2 rm -rf /",
            "env --unset FOO rm -rf /",
            "env --chdir /tmp rm -rf /",
            "sudo --user root rm -rf /",
            "sudo --user=root rm -rf /",
            "sudo --group wheel --chdir /tmp rm -rf /",
            "stdbuf --output L rm -rf /",
            "flock --timeout 5 /tmp/lock rm -rf /",
        ];
        let mut missed = Vec::new();
        for cmd in must_hit {
            if inspect_command(cmd, &[]).is_none() {
                missed.push(cmd);
            }
        }
        assert!(missed.is_empty(), "no firewall hit for: {missed:#?}");
    }

    #[test]
    fn the_firewall_does_not_flag_round_three_syntax_around_safe_commands() {
        let safe = [
            "echo $'\\ca'",
            "echo $'\\c'",
            "X=$'\\c' ls",
            "{fd}>f ls",
            "echo {a,b}",
            "time -f %e ls",
            "time -o out ls",
            "xargs --max-procs 4 echo",
            "xargs --max-args 1 ls",
            "timeout --signal KILL 5 sleep 1",
            "sudo --user root ls",
            "env --unset FOO ls",
            "nice --adjustment 5 ls",
        ];
        let mut flagged = Vec::new();
        for cmd in safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd, h.rule));
            }
        }
        assert!(
            flagged.is_empty(),
            "unexpected firewall hit for: {flagged:#?}"
        );
    }

    #[test]
    fn deeply_nested_substitutions_do_not_overflow_the_stack() {
        // A small stack makes a recursion without a limit fail here, not only on a big paste.
        let handle = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let text = "\"$(".repeat(100_000);
                let _ = inspect_command(&text, &[]);
                let _ = inspect_multiline(&text, &[]);
                let nested = format!("echo {text}rm -rf /");
                let _ = inspect_command(&nested, &[]);
            });
        let joined = handle.map(std::thread::JoinHandle::join);
        assert!(
            matches!(joined, Ok(Ok(()))),
            "inspecting a deep paste failed"
        );
    }

    #[test]
    fn firewall_allows_safe_everyday_commands() {
        let safe = [
            "ls -la",
            "rm -rf ./target/debug",
            "rm -rf /tmp/build-cache",
            "rm -rf /var/tmp/my-scratch-dir",
            "rm foo.txt",
            "DELETE FROM orders WHERE id = 42;",
            "SELECT * FROM users;",
            "kubectl get pods -A",
            "kubectl delete pod web-123",
            "terraform plan",
            "docker system prune",
            "docker ps",
            "systemctl status nginx",
            "systemctl restart nginx",
            "dd if=/dev/zero of=/tmp/test.img bs=1M count=1",
            "chmod -R 755 /srv/myapp",
            "chmod 777 /tmp/scratch",
            "chown -R deploy:deploy /srv/myapp",
            "echo 'hello world'",
        ];
        for cmd in safe {
            assert_eq!(
                inspect_command(cmd, &[]),
                None,
                "unexpected firewall hit for safe command `{cmd}`"
            );
        }
    }

    #[test]
    fn firewall_matches_custom_rules_and_multiline_paste() {
        let custom = vec!["redis-cli flushall".to_string()];
        let hit = inspect_command("sudo redis-cli FLUSHALL", &custom).expect("custom hit");
        assert_eq!(hit.rule, "custom_rule");

        let paste = "echo starting\nsudo reboot\necho done";
        let mhit = inspect_multiline(paste, &[]).expect("multiline hit");
        assert_eq!(mhit.rule, "host_power");

        let sql_paste = "DELETE FROM\n  audit_logs;\n";
        let shit = inspect_multiline(sql_paste, &[]).expect("multiline sql hit");
        assert_eq!(shit.rule, "sql_delete_all");

        // Bare CR-separated multi-line SQL must also be caught.
        let cr_sql = "DELETE FROM\raudit_logs;\r";
        let cr_hit = inspect_multiline(cr_sql, &[]).expect("bare CR multiline sql hit");
        assert_eq!(cr_hit.rule, "sql_delete_all");
    }

    #[test]
    fn toctou_broadcast_and_prod_set_expansion_checks() {
        let (p1, p2, p3) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        // Same set or subset is allowed; any new PROD pane fails closed.
        assert!(!prod_set_expanded(&[p1, p2], &[p1, p2]));
        assert!(!prod_set_expanded(&[p1, p2], &[p1]));
        assert!(prod_set_expanded(&[p1], &[p1, p3]));
        assert!(prod_set_expanded(&[], &[p1]));

        // Broadcast starting while dialog was open fails closed.
        assert!(broadcast_targets_expanded(false, &[], true, &[p1, p2]));
        assert!(!broadcast_targets_expanded(false, &[], false, &[]));
        // Broadcast stopping or shrinking while dialog was open is safe.
        assert!(!broadcast_targets_expanded(true, &[p1, p2], false, &[]));
        assert!(!broadcast_targets_expanded(
            true,
            &[p1, p2, p3],
            true,
            &[p1, p2]
        ));
        // Broadcast gaining a new pane while dialog was open fails closed.
        assert!(broadcast_targets_expanded(
            true,
            &[p1, p2],
            true,
            &[p1, p2, p3]
        ));
    }
}
