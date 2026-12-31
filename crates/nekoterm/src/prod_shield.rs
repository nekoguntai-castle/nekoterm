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

/// How many `$(` may open inside double quotes inside `$( )` before the scan gives up.
const MAX_SUBSTITUTION_NESTING: usize = 32;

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

/// The patterns exactly as stored, none dropped for what the reader cannot use (too long, a
/// control character, past the 64th): the list editor opens with these, so saving it shows the
/// limit that an entry breaks instead of deleting the entry unseen.
pub fn stored_custom_rules(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(CUSTOM_RULES_KEY)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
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
///
/// A full-screen program (tmux, screen, an editor) draws on the alternate screen, where nothing
/// typed is read at all: that is a limit of its own, whatever the marks say.
pub fn firewall_limit(
    is_production: bool,
    firewall_on: bool,
    marks_seen: bool,
    alt_screen: bool,
) -> Option<Limit> {
    if !is_production || !firewall_on {
        None
    } else if alt_screen {
        Some(Limit::FullScreen)
    } else if !marks_seen {
        Some(Limit::NoMarks)
    } else {
        None
    }
}

/// Why a Production pane's firewall is limited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// The shell sends no prompt marks: a command is read from the screen.
    NoMarks,
    /// A full-screen program owns the screen: commands typed in it are not checked.
    FullScreen,
}

impl Limit {
    /// What the tooltip says about a limited pane of a local shell.
    #[cfg(test)]
    pub fn tip(self) -> &'static str {
        self.tip_for(false)
    }

    /// What the tooltip says about a limited pane; `remote`: its shell runs on a server, where the
    /// snippet has to be set up on the server itself.
    pub fn tip_for(self, remote: bool) -> &'static str {
        match (self, remote) {
            (Limit::NoMarks, false) => LIMITED_TIP,
            (Limit::NoMarks, true) => LIMITED_TIP_REMOTE,
            (Limit::FullScreen, _) => FULL_SCREEN_TIP,
        }
    }
}

/// What the tooltip says about a limited pane on a server. The snippet has to run in the server's
/// own shell, so the tip says what to do there; the palette entry shows the snippet to copy.
pub const LIMITED_TIP_REMOTE: &str = "Prod Shield reads commands from the screen on this server, so a long or wrapped command may be checked in part. For the full check, add the NekoTerm shell snippet to the server's shell start file (Palette: Set up shell integration... shows it), then reconnect.";

/// What the tooltip says about a Production pane that runs a full-screen program.
pub const FULL_SCREEN_TIP: &str = "Full-screen program: commands are not checked.";

/// The word added to the Production badge of a limited pane.
pub const LIMITED_WORD: &str = "limited";

/// What the tooltip says about a limited pane.
pub const LIMITED_TIP: &str = "Prod Shield is limited here: this shell sends no prompt marks (shell integration), so a command is read from the screen and may be checked in part. Palette: Set up shell integration....";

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

/// Whether a keystroke submits the current command line in a shell. Decided by the bytes the
/// key sends (`keys::key_to_bytes_with_mode`), not by a list of key names: Ctrl+Enter, Alt+Enter,
/// Ctrl+Shift+M and Ctrl+Shift+J all send a CR or LF, and the shell runs the line.
pub fn is_submit_key(
    key: &str,
    key_char: Option<&str>,
    mods: crate::keys::Mods,
    mode: alacritty_terminal::term::TermMode,
) -> bool {
    crate::keys::key_to_bytes_with_mode(key, key_char, mods, mode)
        .is_some_and(|bytes| bytes_submit_line(&bytes))
}

/// Whether input bytes run the command line in a shell: a CR or LF, Ctrl+O (bash
/// `operate-and-get-next` and zsh `accept-line-and-down-history` both run the line), or the
/// Kitty keyboard protocol's Enter (`CSI 13 u`, with or without modifiers).
pub fn bytes_submit_line(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| matches!(b, b'\r' | b'\n' | 0x0f)) || is_kitty_enter(bytes)
}

/// Whether text committed through the platform's text input (an input method, dictation, an
/// on-screen keyboard) must be read by the firewall before it is sent: the firewall is armed, the
/// terminal is not hiding what is typed (a password), and the text ends a line, so it would run a
/// command no Enter key ever submitted. Such text takes the paste's road.
pub fn commit_needs_check(firewall_armed: bool, input_hidden: bool, text: &str) -> bool {
    firewall_armed && !input_hidden && bytes_submit_line(text.as_bytes())
}

/// `CSI 13 u` or `CSI 13 ; modifiers u`; not another key whose number starts with 13 or ends in
/// something else (`CSI 13 ; 2 ~` is Shift+F3).
fn is_kitty_enter(bytes: &[u8]) -> bool {
    let Some(rest) = bytes.strip_prefix(b"\x1b[13") else {
        return false;
    };
    if !matches!(rest.first(), Some(b'u' | b';')) {
        return false;
    }
    rest.iter()
        .find(|b| !(b.is_ascii_digit() || matches!(b, b';' | b':')))
        .is_some_and(|b| *b == b'u')
}

/// The title and message of the question for a firewall hit. Two rules are not about a destructive
/// command but about the check being unable to read the line: they do not say "destructive".
/// `receivers`: the panes a broadcast types into (more than one: the broadcast wording).
pub fn block_wording(rule: &str, receivers: usize) -> (String, String) {
    match rule {
        "line_too_long" => (
            "Run this line?".into(),
            "Prod Shield could not read the whole line.".into(),
        ),
        "echo_pending" => (
            "Run this line?".into(),
            "The screen has not caught up with what you typed, so Prod Shield cannot see the command."
                .into(),
        ),
        _ if receivers > 1 => (
            "PROD SHIELD: Run destructive command?".into(),
            format!(
                "Prod Shield blocked this command before Enter because broadcast typing targets {receivers} panes including Production."
            ),
        ),
        _ => (
            "PROD SHIELD: Run destructive command?".into(),
            "Prod Shield blocked this command before Enter on a Production pane. Review it before running.".into(),
        ),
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
///
/// The screen is only what the shell has echoed so far, so the pane's own record of what it typed
/// (`pending`) is checked too. Two reads fail closed instead of checking a part: a line that was
/// cut (`InputRead::cut`), and keys edited into the line (history, completion, cursor keys) that
/// have not been echoed yet.
pub fn firewall_check(
    read: Option<&crate::shell_state::InputRead>,
    pending: &Pending,
    custom_rules: &[String],
) -> Option<(String, FirewallHit)> {
    let read = read?;
    if let Some(found) = inspect_candidates(&read.candidates, custom_rules) {
        return Some(found);
    }
    if let Pending::Text(typed) = pending
        && let Some(found) = inspect_candidates(std::slice::from_ref(typed), custom_rules)
    {
        return Some(found);
    }
    if read.cut {
        return Some((
            read.text.clone(),
            hit(
                "line_too_long",
                "The command line is too long to check in full",
                &read.text,
            ),
        ));
    }
    if *pending == Pending::Unknown {
        return Some((
            read.text.clone(),
            hit(
                "echo_pending",
                "The last keys typed have not appeared on the screen yet, so the line cannot be checked",
                &read.text,
            ),
        ));
    }
    None
}

/// Inspect text about to be pasted into a pane that already holds `prefixes` (what is typed on
/// its line): the paste alone, and the typed text with the paste's first line, because a line
/// break in the paste runs the two together (`rm -rf ` typed, `/` and a line break pasted).
pub fn inspect_paste(
    prefixes: &[String],
    text: &str,
    custom_rules: &[String],
) -> Option<FirewallHit> {
    if let Some(found) = inspect_multiline(text, custom_rules) {
        return Some(found);
    }
    let first = text.split(['\n', '\r']).next().unwrap_or("");
    prefixes
        .iter()
        .filter(|p| !p.trim().is_empty())
        .find_map(|p| inspect_command(&format!("{p}{first}"), custom_rules))
}

/// How long after the last typed key a screen that has shown nothing new may still be waiting
/// for the echo.
pub const ECHO_GRACE_NS: u64 = 1_000_000_000;

/// The longest typed line the record keeps.
const TYPED_LINE_CAP: usize = 4096;

/// What a pane itself typed on the current line, kept per terminal where input is written. The
/// screen shows only what the shell has echoed; on a slow link the last keys are still on their
/// way when Enter is pressed. The record is exact while the line was only typed (printable keys,
/// Backspace, Ctrl+C, Ctrl+U); any other key (Tab, history, cursor keys, ...) makes the shell edit
/// the line in ways not tracked, and the record says so until the line ends.
#[derive(Clone, Debug)]
pub struct TypedLine {
    text: String,
    exact: bool,
    last_typed_ns: u64,
    /// Keys typed that the record cannot follow, and the output batch count when the first of them
    /// was typed: each output batch can have shown at most one of them.
    inexact: u32,
    batch_at_first: u64,
}

impl Default for TypedLine {
    fn default() -> Self {
        TypedLine {
            text: String::new(),
            exact: true,
            last_typed_ns: 0,
            inexact: 0,
            batch_at_first: 0,
        }
    }
}

/// What the record says about keys the screen may not show yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    /// Nothing outstanding.
    Settled,
    /// The line, exactly as typed: check it as well as the screen.
    Text(String),
    /// Keys the record cannot follow were typed and nothing has been shown since.
    Unknown,
}

impl TypedLine {
    fn end_line(&mut self) {
        self.text.clear();
        self.exact = true;
        self.inexact = 0;
    }

    /// A key the record cannot follow (`batches`: output batches shown so far).
    fn mark_inexact(&mut self, batches: u64) {
        self.exact = false;
        // Settle first: the batches that came since count against the keys already outstanding,
        // so a key typed long after the first one does not inherit its old credit.
        let seen = batches.saturating_sub(self.batch_at_first);
        self.inexact = self
            .inexact
            .saturating_sub(u32::try_from(seen).unwrap_or(u32::MAX));
        self.batch_at_first = batches;
        self.inexact = self.inexact.saturating_add(1);
    }

    /// Record input written to the session, unless the terminal does not echo it (a password
    /// prompt): then the record is dropped, so a secret never sits in it.
    pub fn input(&mut self, data: &[u8], now_ns: u64, batches: u64, echo_off: bool) {
        if echo_off {
            self.end_line();
        } else {
            self.typed(data, now_ns, batches);
        }
    }

    fn push(&mut self, c: char, batches: u64) {
        if !self.exact {
            self.mark_inexact(batches);
            return;
        }
        if self.text.len() + c.len_utf8() > TYPED_LINE_CAP {
            self.text.clear();
            self.mark_inexact(batches);
        } else {
            self.text.push(c);
        }
    }

    /// Record bytes written as typed input (`now_ns`: when).
    pub fn typed(&mut self, data: &[u8], now_ns: u64, batches: u64) {
        self.last_typed_ns = now_ns;
        let text = String::from_utf8_lossy(data);
        let mut chars = text.chars().peekable();
        let mut pasting = false;
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                let mut seq = String::new();
                if chars.next_if_eq(&'[').is_some() {
                    for n in chars.by_ref() {
                        seq.push(n);
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                } else {
                    // Alt plus a key.
                    chars.next();
                }
                match seq.as_str() {
                    "200~" => pasting = true,
                    "201~" => pasting = false,
                    // The Kitty keyboard protocol's Enter.
                    s if s.ends_with('u') && s.split([';', ':', 'u']).next() == Some("13") => {
                        self.end_line()
                    }
                    _ => self.mark_inexact(batches),
                }
                continue;
            }
            if pasting {
                match c {
                    '\r' | '\n' => self.push('\n', batches),
                    c if c.is_control() && c != '\t' => self.mark_inexact(batches),
                    c => self.push(c, batches),
                }
                continue;
            }
            match c {
                '\r' | '\n' => self.end_line(),
                '\u{7f}' | '\u{8}' => {
                    if self.exact {
                        self.text.pop();
                    } else {
                        self.mark_inexact(batches);
                    }
                }
                // Ctrl+C and Ctrl+U end or empty the line, Ctrl+D ends it (end of input).
                '\u{3}' | '\u{4}' | '\u{15}' => self.end_line(),
                c if c.is_control() => self.mark_inexact(batches),
                c => self.push(c, batches),
            }
        }
    }

    /// What may still be on its way to the screen. `batches` counts the output batches the pane
    /// has shown so far; a batch accounts for at most one key the record could not follow, so
    /// Up, Up, Enter stays unknown until two batches came.
    pub fn pending(&self, batches: u64, now_ns: u64) -> Pending {
        if self.exact {
            if self.text.trim().is_empty() {
                Pending::Settled
            } else {
                Pending::Text(self.text.clone())
            }
        } else if u64::from(self.inexact) > batches.saturating_sub(self.batch_at_first)
            && now_ns.saturating_sub(self.last_typed_ns) < ECHO_GRACE_NS
        {
            Pending::Unknown
        } else {
            Pending::Settled
        }
    }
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
        return check_sql_segments(&split_segments(&collapsed));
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
        // The patterns run on the whole text too (`redis-cli -h h:6379 flushall # nightly` loses
        // its head to the prompt strip), unless they already hit the stripped-off part alone: a
        // pattern that is the shell prompt's own text (a path or host name) would ask on every
        // Enter.
        // Only those patterns are left out; the others still run on the whole text.
        let tail = stripped.trim();
        let prompt = whole
            .strip_suffix(tail)
            .unwrap_or_else(|| whole.find(tail).map_or("", |i| &whole[..i]));
        let rules: Vec<String> = custom_rules
            .iter()
            .filter(|r| check_custom_rules_literal(prompt, std::slice::from_ref(*r)).is_none())
            .cloned()
            .collect();
        return inspect_text(whole, &rules, depth);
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
                        | "mkswap"
                        | "mke2fs"
                        | "dd"
                        | "wipefs"
                        | "fdisk"
                        | "parted"
                        | "gdisk"
                        | "sgdisk"
                        | "shred"
                        | "blkdiscard"
                        | "mv"
                        | "kill"
                        | "redis-cli"
                        | "valkey-cli"
                        | "keydb-cli"
                        | "mongo"
                        | "mongosh"
                        | "watch"
                        | "tee"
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
    if let Some(hit) = check_docker_bulk(stripped) {
        return Some(hit);
    }
    // `$(pwd)` and `` `pwd` `` are the current directory: read them as `$PWD`, which is one word
    // (the segment split would cut `rm -rf $(pwd)/..` at the parenthesis).
    let pwd_text = stripped.replace("$(pwd)", "$PWD").replace("`pwd`", "$PWD");
    let stripped = pwd_text.as_str();
    if let Some(hit) = check_sql_segments(&split_segments(stripped)) {
        return Some(hit);
    }
    // `$(...)` and backticks inside double quotes still run.
    for inner in quoted_substitutions(stripped) {
        if let Some(hit) = inspect_nested(&inner, custom_rules, depth, stripped) {
            return Some(hit);
        }
    }
    for (seg, piped) in split_commands_piped(stripped) {
        let seg_trimmed = seg.trim();
        if seg_trimmed.is_empty() {
            continue;
        }
        let tokens = tokenize(seg_trimmed);
        if tokens.is_empty() {
            continue;
        }
        if let Some(hit) = check_device_redirect(seg_trimmed) {
            return Some(hit);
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
        if let Some(hit) = check_command_tokens(cmd_tokens, seg_trimmed, custom_rules, depth, piped)
        {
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
    split_marked(line, shell)
        .into_iter()
        .map(|(seg, _)| seg)
        .collect()
}

/// [`split_commands`], each segment with whether a single `|` joined it to the one before (its
/// standard input is that command's output).
fn split_commands_piped(line: &str) -> Vec<(String, bool)> {
    split_marked(line, true)
}

fn split_marked(line: &str, shell: bool) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    // The segment being built follows a single `|`.
    let mut seg_piped = false;
    macro_rules! cut {
        ($next_piped:expr) => {
            out.push((
                std::mem::take(&mut cur),
                std::mem::replace(&mut seg_piped, $next_piped),
            ))
        };
    }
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
            ';' | '\n' => cut!(false),
            '|' => {
                let or = chars.peek() == Some(&'|');
                if or {
                    chars.next();
                }
                cut!(!or);
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                cut!(false);
            }
            '&' if shell && !was_redir && chars.peek() != Some(&'>') => cut!(false),
            '(' | ')' | '`' if shell => cut!(false),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push((cur, seg_piped));
    }
    out
}

/// Index of the `)` that closes a `$(` whose contents start at `start`, or `chars.len()` when it
/// never closes. Quotes, `$'...'` strings, escapes and nested `$(` inside double quotes are
/// respected, so a `)` in a string does not end the substitution early.
fn substitution_end(chars: &[char], start: usize, level: usize) -> usize {
    // Nested `"$(` this deep is not a command line: treat it as never closing, so the whole rest
    // is inspected as the payload and the recursion stays bounded.
    if level >= MAX_SUBSTITUTION_NESTING {
        return chars.len();
    }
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
                j = substitution_end(chars, j + 2, level + 1);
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
            let end = substitution_end(&chars, start, 0);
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
    // `{name}>file`: a named descriptor in place of the number.
    let named = tok
        .strip_prefix('{')
        .and_then(|r| r.split_once('}'))
        .filter(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    let t = match named {
        Some((_, after)) => after,
        None => tok.trim_start_matches(|c: char| c.is_ascii_digit()),
    };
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
            // `\cX` is a control character; it never swallows the closing quote.
            chars.next();
            if chars.peek() != Some(&'\'') {
                chars.next();
            }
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

/// Skip the options of a wrapper command. `value_flags` take the next word as their value;
/// every other word that starts with `-` is a flag on its own (`--name=value` included).
fn skip_options<'a>(mut tokens: &'a [String], value_flags: &[&str]) -> &'a [String] {
    while let Some(arg) = tokens.first() {
        if arg == "--" {
            return &tokens[1..];
        }
        if value_flags.contains(&arg.as_str()) {
            tokens = tokens.get(2..).unwrap_or(&[]);
        } else if arg.starts_with('-') && arg.len() > 1 {
            tokens = &tokens[1..];
        } else {
            break;
        }
    }
    tokens
}

/// The sudo options that take the next word as their value.
const SUDO_VALUE_FLAGS: &[&str] = &[
    "-u",
    "-g",
    "-h",
    "-p",
    "-r",
    "-t",
    "-C",
    "-T",
    "-D",
    "-R",
    "-U",
    "--user",
    "--group",
    "--host",
    "--prompt",
    "--role",
    "--type",
    "--chdir",
    "--chroot",
    "--close-from",
    "--command-timeout",
    "--other-user",
];

/// `sudo -s CMD` and `sudo -i CMD` run CMD through the user's shell (`$SHELL -c CMD`): the words
/// after the options are a command line, not a program name. `args` are the words after `sudo`.
fn sudo_shell_payload(args: &[String]) -> Option<String> {
    let mut shell = false;
    let mut i = 0;
    while let Some(a) = args.get(i).map(String::as_str) {
        if a == "--" {
            i += 1;
            break;
        }
        if SUDO_VALUE_FLAGS.contains(&a) {
            i += 2;
        } else if matches!(a, "--shell" | "--login") {
            shell = true;
            i += 1;
        } else if let Some(cluster) = a.strip_prefix('-').filter(|c| !c.starts_with('-')) {
            shell |= cluster.contains(['s', 'i']);
            i += 1;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    let rest = args.get(i..).unwrap_or(&[]);
    (shell && !rest.is_empty()).then(|| rest.join(" "))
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
                if let Some(line) = sudo_shell_payload(&tokens[1..]) {
                    payloads.push(line);
                    tokens = &[];
                } else {
                    tokens = skip_options(&tokens[1..], SUDO_VALUE_FLAGS);
                }
            }
            "doas" => tokens = skip_options(&tokens[1..], &["-u", "-C"]),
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
                    } else if matches!(arg.as_str(), "-u" | "-C" | "--unset" | "--chdir") {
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
            "xargs" => {
                tokens = skip_options(
                    &tokens[1..],
                    &[
                        "-a",
                        "-d",
                        "-E",
                        "-I",
                        "-L",
                        "-n",
                        "-P",
                        "-s",
                        "--arg-file",
                        "--delimiter",
                        "--max-args",
                        "--max-chars",
                        "--max-procs",
                        "--process-slot-var",
                    ],
                );
            }
            "stdbuf" => {
                tokens = skip_options(
                    &tokens[1..],
                    &["-i", "-o", "-e", "--input", "--output", "--error"],
                );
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
            "nohup" | "setsid" | "command" => tokens = skip_options(&tokens[1..], &[]),
            // `watch [-n SECONDS] COMMAND`: runs the command again and again.
            "watch" => {
                tokens = skip_options(&tokens[1..], &["-n", "--interval"]);
                // The words are one command line for `sh -c`: `watch 'rm -rf /'` is quoted into a
                // single word, so the line is looked at again as a command line of its own.
                // Only a single word is such a line: several words are checked as the command they
                // are, and joining them again would lose their quotes (`watch echo "rm -rf /"`).
                if let [only] = tokens {
                    payloads.push(only.clone());
                }
            }
            "time" => {
                tokens = skip_options(&tokens[1..], &["-f", "-o", "--format", "--output"]);
            }
            "exec" => tokens = skip_options(&tokens[1..], &["-a"]),
            "nice" => tokens = skip_options(&tokens[1..], &["-n", "--adjustment"]),
            "ionice" => {
                tokens = skip_options(
                    &tokens[1..],
                    &[
                        "-c",
                        "-n",
                        "-p",
                        "-P",
                        "-u",
                        "--class",
                        "--classdata",
                        "--pid",
                        "--pgid",
                        "--uid",
                    ],
                );
            }
            "timeout" => {
                tokens = skip_options(&tokens[1..], &["-k", "-s", "--kill-after", "--signal"]);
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
    piped: bool,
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
        // `sh <<< "cmd"`: a here-string is the command line.
        if let Some(text) = here_string(args)
            && let Some(hit) = inspect_nested(&text, custom_rules, depth, raw_seg)
        {
            return Some(hit);
        }
        // `... | sh`: a shell that reads its commands from a pipe runs whatever the left side
        // prints, which cannot be read here.
        if piped && inner.is_none() && cmd_lower != "su" && reads_commands_from_stdin(args) {
            return Some(hit(
                "pipe_to_shell",
                "Runs piped text as commands (| sh)",
                raw_seg,
            ));
        }
    }

    // `eval ARGS` runs its words as one command line.
    if cmd_lower == "eval" {
        let inner = args.join(" ");
        if !inner.trim().is_empty()
            && let Some(hit) = inspect_nested(&inner, custom_rules, depth, raw_seg)
        {
            return Some(hit);
        }
    }

    // Inspect SQL passed to CLI DB clients (`psql -c "..."`, `mysql -e "..."`, `sqlite3 db "..."`).
    if SQL_CLIENTS.contains(&cmd_lower.as_str()) {
        for arg in args {
            for piece in split_segments(arg) {
                if let Some(hit) = check_sql(piece.trim()) {
                    return Some(hit);
                }
            }
        }
    }

    // `find ... -delete` and `find ... -exec rm`.
    if cmd_lower == "find"
        && let Some(hit) = check_find(args, raw_seg)
    {
        return Some(hit);
    }

    // PowerShell and cmd.
    if let Some(hit) = check_windows_shell(&cmd_lower, raw_seg) {
        return Some(hit);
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
        && args.iter().any(|a| {
            let a = a.to_ascii_lowercase();
            a.starts_with("of=/dev/")
                && !matches!(
                    &a[3..],
                    "/dev/null" | "/dev/zero" | "/dev/stdout" | "/dev/stderr" | "/dev/tty"
                )
        })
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

    if let Some(hit) = check_copy_onto_disk(&cmd_lower, args, raw_seg) {
        return Some(hit);
    }
    // Moving the root or a system folder away (`mv / /dev/null`).
    if cmd_lower == "mv"
        && let Some(hit) = check_mv_root(args, raw_seg)
    {
        return Some(hit);
    }
    // `kill -9 -1`: the signal goes to every process the user may signal.
    if cmd_lower == "kill" && args.len() >= 2 && args.last().is_some_and(|a| a == "-1") {
        return Some(hit(
            "kill_all",
            "Signals every process (kill ... -1)",
            raw_seg,
        ));
    }
    // A database emptied from the command line.
    if matches!(cmd_lower.as_str(), "redis-cli" | "valkey-cli" | "keydb-cli")
        && first_positional(
            args,
            &[
                "-h", "-p", "-s", "-a", "-u", "-n", "-r", "-i", "--user", "--pass", "--sni",
                "--cacert", "--cert", "--key",
            ],
        )
        .is_some_and(|c| matches!(c.to_ascii_lowercase().as_str(), "flushall" | "flushdb"))
    {
        return Some(hit(
            "redis_flush",
            "Empties a Redis database (flushall / flushdb)",
            raw_seg,
        ));
    }
    if matches!(cmd_lower.as_str(), "mongo" | "mongosh")
        && args.iter().any(|a| {
            let a = a.to_ascii_lowercase();
            a.contains("dropdatabase(") || a.contains(".drop(")
        })
    {
        return Some(hit(
            "mongo_drop",
            "Drops a MongoDB database or collection",
            raw_seg,
        ));
    }

    // `mkswap` on a device wipes it; on a file (`mkswap /swapfile`) it is everyday work.
    if cmd_lower == "mkswap" && args.iter().any(|a| a.starts_with("/dev/")) {
        return Some(hit(
            "disk_wipe",
            "Erases a device to make swap space (mkswap /dev/...)",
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

/// The SQL command-line clients: their arguments and, on a line that runs one, every segment are
/// read as SQL.
const SQL_CLIENTS: &[&str] = &[
    "psql", "mysql", "mariadb", "sqlite3", "sqlcmd", "usql", "pgcli", "mycli",
];

/// The text of a here-string (`<<< text`) among the arguments of a shell.
fn here_string(args: &[String]) -> Option<String> {
    args.iter().enumerate().find_map(|(i, a)| {
        let rest = a.strip_prefix("<<<")?;
        if rest.is_empty() {
            args.get(i + 1).cloned()
        } else {
            Some(rest.to_string())
        }
    })
}

/// Whether a shell given these arguments reads its commands from standard input: `-s`, or no
/// script file among them.
fn reads_commands_from_stdin(args: &[String]) -> bool {
    args.iter().any(|a| a == "-s")
        || !args
            .iter()
            .any(|a| !a.starts_with('-') && redirection_words(a).is_none())
}

/// Words that narrow what `find` acts on.
const FIND_FILTERS: &[&str] = &[
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-wholename",
    "-iwholename",
    "-regex",
    "-iregex",
    "-type",
    "-mtime",
    "-mmin",
    "-atime",
    "-amin",
    "-ctime",
    "-cmin",
    "-newer",
    "-size",
    "-user",
    "-group",
    "-uid",
    "-gid",
    "-perm",
    "-empty",
];

/// `find` that deletes (`-delete`, or `-exec rm`) over the root, the home directory, a system
/// directory or the current directory with nothing narrowing it. The root is asked about even
/// with a filter; `find /var/log -name '*.gz' -delete` and `find . -name '*.o' -delete` are not.
fn check_find(args: &[String], raw_seg: &str) -> Option<FirewallHit> {
    let mut rest = args;
    while let Some(first) = rest.first() {
        if matches!(first.as_str(), "-H" | "-L" | "-P") || first.starts_with("-O") {
            rest = &rest[1..];
        } else if first == "-D" {
            rest = rest.get(2..).unwrap_or(&[]);
        } else {
            break;
        }
    }
    let start = rest
        .iter()
        .position(|a| (a.starts_with('-') && a.len() > 1) || a == "(" || a == "!")
        .unwrap_or(rest.len());
    let (paths, expr) = rest.split_at(start);
    let deletes = expr.iter().any(|a| a == "-delete")
        || expr.windows(2).any(|w| {
            matches!(w[0].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")
                && matches!(
                    command_basename(&w[1]).to_ascii_lowercase().as_str(),
                    "rm" | "shred" | "unlink" | "rmdir"
                )
        });
    if !deletes {
        return None;
    }
    let filtered = expr.iter().any(|a| FIND_FILTERS.contains(&a.as_str()));
    let at_root = paths.iter().any(|p| p == "/" || p == "/*");
    let broad = paths.is_empty() || paths.iter().any(|p| is_dangerous_rm_target(p));
    (at_root || (broad && !filtered)).then(|| {
        hit(
            "find_delete",
            "Deletes everything under a broad starting point (find ... -delete / -exec rm)",
            raw_seg,
        )
    })
}

/// PowerShell and cmd commands that wipe or stop a Windows host. Read from the raw words of the
/// segment, because `tokenize` takes a backslash for an escape and `C:\Windows` would lose its
/// separators.
fn check_windows_shell(cmd_lower: &str, raw_seg: &str) -> Option<FirewallHit> {
    let words: Vec<&str> = raw_seg
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'']))
        .collect();
    let at = words
        .iter()
        .position(|w| command_basename(w).eq_ignore_ascii_case(cmd_lower))?;
    let args = &words[at + 1..];
    // A PowerShell switch, possibly shortened (`-r`, `-Rec`, `-fo`): `-name` and `-name:$true`.
    let switch = |name: &str, min: usize| {
        args.iter().any(|a| {
            let stem = a
                .strip_prefix('-')
                .map(|s| s.split(':').next().unwrap_or("").to_ascii_lowercase());
            stem.is_some_and(|s| s.len() >= min && name.starts_with(&s))
        })
    };
    // A cmd switch (`/s`, `/q`).
    let slash = |sw: &str| args.iter().any(|a| a.eq_ignore_ascii_case(sw));
    let targets = || {
        args.iter()
            .filter(|a| !a.starts_with('-') && !(a.starts_with('/') && a.len() <= 3))
            .any(|a| is_dangerous_windows_target(a))
    };
    match cmd_lower {
        "stop-computer" | "restart-computer" => Some(hit(
            "host_power",
            &format!("Shuts down or restarts the host ({cmd_lower})"),
            raw_seg,
        )),
        "format-volume" | "clear-disk" => Some(hit(
            "disk_wipe",
            &format!("Formats or erases a disk ({cmd_lower})"),
            raw_seg,
        )),
        "format" if args.iter().any(|a| is_drive_spec(a)) => {
            Some(hit("disk_wipe", "Formats a drive (format)", raw_seg))
        }
        "remove-item" | "ri" if switch("recurse", 1) && switch("force", 2) && targets() => {
            Some(hit(
                "rm_destructive",
                "Destructive recursive force removal (Remove-Item -Recurse -Force)",
                raw_seg,
            ))
        }
        "del" | "erase" | "rd" | "rmdir" if slash("/s") && targets() => Some(hit(
            "rm_destructive",
            &format!("Destructive recursive removal ({cmd_lower} /s)"),
            raw_seg,
        )),
        _ => None,
    }
}

/// `D:` or `D:\`.
fn is_drive_spec(arg: &str) -> bool {
    let b = arg.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\')
}

/// A Windows path whose removal is broad: a drive path, a share, the root, the home directory.
fn is_dangerous_windows_target(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    let b = lower.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || lower.starts_with("\\\\")
        || matches!(lower.as_str(), "\\" | "/" | "~" | "$home")
        || [
            "$home\\",
            "$env:userprofile",
            "$env:systemroot",
            "$env:windir",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
}

/// Whether `name` is a block device node of a disk (`/dev/sda`, `/dev/sda1`, `/dev/nvme0n1p2`,
/// `/dev/vda`, `/dev/mmcblk0p1`): the place a redirection must never write to by slip.
fn is_disk_device(name: &str) -> bool {
    let Some(dev) = name.strip_prefix("/dev/") else {
        return false;
    };
    let digits_from = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // Device-mapper and LVM volumes, and the stable names udev gives disks.
    if dev
        .strip_prefix("mapper/")
        .is_some_and(|r| !r.is_empty() && r != "control")
    {
        return true;
    }
    if let Some(rest) = dev.strip_prefix("disk/by-") {
        return rest.split_once('/').is_some_and(|(_, id)| !id.is_empty());
    }
    // md0, md127, md0p1; loop0; zd0 (ZFS volumes); sr0; dm-0.
    for prefix in ["md", "loop", "zd", "sr", "dm-", "nbd", "rbd"] {
        if let Some(rest) = dev.strip_prefix(prefix) {
            let n = rest.split_once('p').map_or(
                rest,
                |(n, part)| {
                    if digits_from(part) { n } else { "x" }
                },
            );
            return digits_from(n);
        }
    }
    for prefix in ["sd", "hd", "vd", "xvd"] {
        if let Some(rest) = dev.strip_prefix(prefix) {
            let letters = rest.bytes().take_while(u8::is_ascii_lowercase).count();
            return letters > 0 && (rest.len() == letters || digits_from(&rest[letters..]));
        }
    }
    if let Some(rest) = dev.strip_prefix("nvme") {
        // nvme0n1, nvme0n1p2
        let Some((ctrl, ns)) = rest.split_once('n') else {
            return false;
        };
        let ns = ns
            .split_once('p')
            .map_or(ns, |(n, part)| if digits_from(part) { n } else { "x" });
        return digits_from(ctrl) && digits_from(ns);
    }
    if let Some(rest) = dev.strip_prefix("mmcblk") {
        let n = rest
            .split_once('p')
            .map_or(rest, |(n, part)| if digits_from(part) { n } else { "x" });
        return digits_from(n);
    }
    false
}

/// The target words of the unquoted redirections (`>`, `>>`, `2>`, `&>`, `>|`) of a command
/// segment. A `>` inside quotes is text (`grep '>' /dev/sda1`), and so is anything after a
/// backslash.
fn redirect_targets(seg: &str) -> Vec<String> {
    let chars: Vec<char> = seg.chars().collect();
    let mut out = Vec::new();
    let (mut i, mut single, mut double) = (0, false, false);
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if single {
            single = c != '\'';
        } else if double {
            if c == '\\' {
                i += 1;
            } else {
                double = c != '"';
            }
        } else if c == '\\' {
            i += 1;
        } else if c == '\'' {
            single = true;
        } else if c == '"' {
            double = true;
        } else if c == '>' {
            while chars.get(i).is_some_and(|c| matches!(c, '>' | '&' | '|')) {
                i += 1;
            }
            while chars.get(i).is_some_and(|c| c.is_whitespace()) {
                i += 1;
            }
            let mut word = String::new();
            while let Some(&w) = chars.get(i) {
                if w.is_whitespace() || matches!(w, ';' | '|' | '&' | '<' | '>') {
                    break;
                }
                if !matches!(w, '\'' | '"') {
                    word.push(w);
                }
                i += 1;
            }
            out.push(word);
        }
    }
    out
}

/// A redirection whose target is a disk: it overwrites the disk with whatever the command prints
/// (`cat /dev/zero > /dev/sda`, `> /dev/sda`).
fn check_device_redirect(raw_seg: &str) -> Option<FirewallHit> {
    redirect_targets(raw_seg)
        .iter()
        .any(|t| is_disk_device(t))
        .then(|| {
            hit(
                "disk_overwrite",
                "Writes output straight onto a disk (> /dev/sdX)",
                raw_seg,
            )
        })
}

/// `tee` and `cp` that write onto a disk (`... | tee /dev/sda`, `cp image /dev/sda`): `tee` writes
/// every file it is given, `cp` its last word.
fn check_copy_onto_disk(cmd: &str, args: &[String], raw_seg: &str) -> Option<FirewallHit> {
    // The words that are files: not options, and not a redirection with its target.
    let mut words: Vec<&str> = Vec::new();
    // `cp -t DIR` / `--target-directory DIR` name the destination up front.
    let mut target_dir: Option<&str> = None;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        if cmd == "cp" && matches!(a.as_str(), "-t" | "--target-directory") {
            target_dir = args.get(i).map(String::as_str);
            i += 1;
        } else if let Some(d) = a.strip_prefix("--target-directory=") {
            target_dir = Some(d);
        } else if let Some(n) = redirection_words(a) {
            i += n - 1;
        } else if !a.starts_with('-') || a.len() == 1 {
            words.push(a);
        }
    }
    let onto = match cmd {
        "tee" => words.iter().any(|w| is_disk_device(w)),
        // The destination is the last word, or the directory named by `-t`.
        "cp" => match target_dir {
            Some(d) => is_disk_device(d),
            None => words.last().is_some_and(|w| is_disk_device(w)),
        },
        _ => false,
    };
    onto.then(|| {
        hit(
            "disk_overwrite",
            &format!("Writes straight onto a disk ({cmd} /dev/sdX)"),
            raw_seg,
        )
    })
}
/// `mv` of the root (`mv / x`, `mv /* x`), or of a broad folder to `/dev/null`.
fn check_mv_root(args: &[String], raw_seg: &str) -> Option<FirewallHit> {
    let mut pos: Vec<&str> = Vec::new();
    let mut after_dd = false;
    for a in args {
        if !after_dd && a == "--" {
            after_dd = true;
        } else if after_dd || !a.starts_with('-') || a.len() == 1 {
            pos.push(a);
        }
    }
    let (dest, sources) = pos.split_last()?;
    let root = |s: &&str| matches!(*s, "/" | "/*" | "/.");
    let hit_it = sources.iter().any(root)
        || (*dest == "/dev/null" && sources.iter().any(|s| is_dangerous_rm_target(s)));
    hit_it.then(|| {
        hit(
            "mv_root",
            "Moves the root or a system folder away (mv / ...)",
            raw_seg,
        )
    })
}

/// A bulk command on every container, image or volume at once:
/// `docker rm -f $(docker ps -aq)`. The inner listing must be a quiet one with nothing narrowing it
/// (no filter, no `-n`, no `--latest`), and the outer command one that removes or stops.
fn check_docker_bulk(text: &str) -> Option<FirewallHit> {
    for marker in ["$(docker ", "`docker "] {
        let mut from = 0;
        while let Some(at) = text[from..].find(marker) {
            let start = from + at;
            from = start + marker.len();
            let inner_text = &text[from..];
            let end = inner_text.find([')', '`']).unwrap_or(inner_text.len());
            let words: Vec<&str> = inner_text[..end].split_whitespace().collect();
            let lists = matches!(
                words.as_slice(),
                ["ps" | "images", ..]
                    | [
                        "container" | "image" | "volume" | "network",
                        "ls" | "list",
                        ..
                    ]
            );
            let single = |w: &&str| w.starts_with('-') && !w.starts_with("--");
            let quiet = words
                .iter()
                .any(|w| *w == "--quiet" || (single(w) && w.contains('q')));
            let narrowed = words.iter().any(|w| {
                w.starts_with("--filter")
                    || w.starts_with("--last")
                    || *w == "--latest"
                    || (single(w) && w.contains(['f', 'n', 'l']))
            });
            if !lists || !quiet || narrowed {
                continue;
            }
            let outer = text[..start]
                .rsplit([';', '|', '&', '\n'])
                .next()
                .unwrap_or("")
                .split_whitespace()
                .map(command_basename)
                .collect::<Vec<_>>();
            if outer.contains(&"docker")
                && outer
                    .iter()
                    .any(|w| matches!(*w, "rm" | "rmi" | "stop" | "kill" | "restart"))
            {
                return Some(hit(
                    "docker_bulk",
                    "Removes or stops every container, image or volume at once (docker ... $(docker ps -aq))",
                    text,
                ));
            }
        }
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

/// `raw` with its `.` and `..` segments resolved (`/usr/..` is `/`, `a/..` is `.`, `../..` stays
/// as it is: nothing is above the root, and a relative path may climb). `$PWD`, `${PWD}` and `~`
/// stand for a folder like `.` and the home folder; they are kept as the first word.
fn resolve_dot_segments(raw: &str) -> String {
    let absolute = raw.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => match stack.last() {
                Some(last) if *last != ".." => {
                    stack.pop();
                }
                _ if absolute => {}
                _ => stack.push(".."),
            },
            s => stack.push(s),
        }
    }
    let joined = stack.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

fn is_dangerous_rm_target(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    // `$PWD` is the current folder, like `.`.
    let pwd;
    let raw = match raw
        .strip_prefix("$PWD")
        .or_else(|| raw.strip_prefix("${PWD}"))
    {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            pwd = format!(".{rest}");
            pwd.as_str()
        }
        _ => raw,
    };
    // A path with `.` or `..` segments is judged by where it ends up (`/usr/..`, `a/..`, `../..`).
    if raw.split('/').any(|s| s == "." || s == "..") {
        let resolved = resolve_dot_segments(raw);
        // Only climbing (`..`, `../..`): the folders above the current one.
        if resolved.starts_with("..") && resolved.split('/').all(|s| s == "..") {
            return true;
        }
        if resolved != raw {
            return is_dangerous_rm_target(&resolved);
        }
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

/// SQL in a command line, read only where the line is SQL: a segment that starts with a SQL verb
/// (a SQL prompt's statement, a pasted statement), or any segment of a line that runs a SQL
/// client (`echo "DROP TABLE x" | psql`). The quoted words of an ordinary command
/// (`git commit -m "delete from cache"`) are not SQL.
fn check_sql_segments(segs: &[String]) -> Option<FirewallHit> {
    let client_line = segs.iter().any(|s| runs_sql_client(s));
    segs.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && (client_line || starts_with_sql_verb(s)))
        .find_map(check_sql)
}

/// The text with each `/* ... */` comment replaced by one space (an unclosed one runs to the end).
fn strip_sql_block_comments(text: &str) -> String {
    if !text.contains("/*") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("/*") {
        out.push_str(&rest[..open]);
        out.push(' ');
        rest = match rest[open + 2..].find("*/") {
            Some(close) => &rest[open + 2 + close + 2..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

fn starts_with_sql_verb(seg: &str) -> bool {
    strip_sql_block_comments(seg)
        .trim_start_matches(|c: char| c == '(' || c.is_whitespace())
        .split_whitespace()
        .next()
        .is_some_and(|w| {
            matches!(
                w.to_ascii_uppercase().as_str(),
                "DROP" | "TRUNCATE" | "DELETE" | "UPDATE"
            )
        })
}

/// Whether the segment runs a SQL client: as its command (after wrappers such as `sudo`), or after
/// `exec` / `--` (`docker exec db psql`, `kubectl exec pod -- psql`), or in the command text given
/// to `ssh` after the host (`ssh h 'mysql -e ...'`). A client's name elsewhere in a line
/// (`git commit -m "drop table in mysql"`) does not make it a SQL line.
fn runs_sql_client(seg: &str) -> bool {
    let is_client =
        |w: &str| SQL_CLIENTS.contains(&command_basename(w).to_ascii_lowercase().as_str());
    let any_client =
        |tokens: &[String]| tokens.iter().any(|t| t.split_whitespace().any(&is_client));
    let all = tokenize(seg.trim());
    let mut payloads = Vec::new();
    let tokens = strip_wrappers(&all, &mut payloads);
    let Some(first) = tokens.first() else {
        return false;
    };
    if is_client(first) {
        return true;
    }
    if let Some(i) = tokens.iter().position(|t| t == "exec" || t == "--")
        && any_client(&tokens[i + 1..])
    {
        return true;
    }
    if command_basename(first).eq_ignore_ascii_case("ssh") {
        // The first word that is not an option (or an option's value) is the host.
        let mut i = 1;
        while let Some(t) = tokens.get(i) {
            if !t.starts_with('-') {
                break;
            }
            let takes_value = t.len() == 2
                && matches!(
                    t.as_str(),
                    "-p" | "-i"
                        | "-l"
                        | "-o"
                        | "-J"
                        | "-F"
                        | "-L"
                        | "-R"
                        | "-D"
                        | "-b"
                        | "-c"
                        | "-E"
                        | "-e"
                        | "-m"
                        | "-O"
                        | "-Q"
                        | "-S"
                        | "-W"
                        | "-w"
                        | "-B"
                        | "-I"
                );
            i += if takes_value { 2 } else { 1 };
        }
        return any_client(tokens.get(i + 1..).unwrap_or(&[]));
    }
    false
}

/// Match destructive SQL statements case-insensitively on word boundaries: `DROP` of a database,
/// table, schema, user, role, view or index; `TRUNCATE` (the TABLE word is optional; the shell
/// `truncate -s 0 file` has an option and is not SQL); `DELETE FROM` and `UPDATE ... SET` without
/// `WHERE`.
fn check_sql(seg: &str) -> Option<FirewallHit> {
    // A `/* ... */` comment is white space to SQL: `DROP/**/TABLE x` is `DROP TABLE x`.
    let decommented = strip_sql_block_comments(seg);
    let seg = decommented.as_str();
    let words: Vec<String> = seg
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_uppercase())
        .collect();
    if words.len() < 2 {
        return None;
    }
    // `truncate -s 0 file`: an option right after the word is the shell command. A later `--` is
    // a SQL comment (`TRUNCATE x -- note`).
    let raw: Vec<&str> = seg
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
        .collect();
    let has_option = raw
        .iter()
        .position(|w| w.eq_ignore_ascii_case("truncate"))
        .and_then(|i| raw.get(i + 1))
        .is_some_and(|w| w.starts_with('-'));
    for i in 0..words.len().saturating_sub(1) {
        if words[i] == "DROP"
            && matches!(
                words[i + 1].as_str(),
                "DATABASE" | "TABLE" | "SCHEMA" | "USER" | "ROLE" | "VIEW" | "INDEX"
            )
        {
            return Some(hit(
                "sql_drop",
                &format!("Destructive SQL statement (DROP {})", words[i + 1]),
                seg,
            ));
        }
        if words[i] == "TRUNCATE" && (words[i + 1] == "TABLE" || !has_option) {
            return Some(hit(
                "sql_truncate",
                "Destructive SQL statement (TRUNCATE)",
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
        if words[i] == "UPDATE" {
            let tail = &words[i + 1..];
            if tail.iter().any(|w| w == "SET") && !tail.iter().any(|w| w == "WHERE") {
                return Some(hit(
                    "sql_update_all",
                    "Destructive SQL statement (UPDATE without WHERE)",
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

/// The words of `text` for matching a blocked pattern: every capital folded (all alphabets),
/// quotes dropped, any run of white space (a tab too) one separator.
fn pattern_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['\'', '"'], "")
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Whether `needle` words come in order among `tokens`, where only options (and the one word
/// that follows an option) may stand between them: `redis-cli flushall` meets
/// `redis-cli -n 3 flushall`, not `redis-cli get flushall`.
fn words_in_order(needle: &[String], tokens: &[String]) -> bool {
    if needle.len() < 2 {
        return false;
    }
    'start: for (start, first) in tokens.iter().enumerate() {
        if *first != needle[0] {
            continue;
        }
        let mut i = start + 1;
        for word in &needle[1..] {
            loop {
                match tokens.get(i) {
                    Some(t) if t == word => {
                        i += 1;
                        break;
                    }
                    Some(t) if t.starts_with('-') && t.len() > 1 => {
                        i += 1;
                        if tokens
                            .get(i)
                            .is_some_and(|v| !v.starts_with('-') && v != word)
                        {
                            i += 1;
                        }
                    }
                    _ => continue 'start,
                }
            }
        }
        return true;
    }
    false
}

/// The patterns contained in `text` as it reads: words joined by one space, capitals folded,
/// quotes dropped.
fn check_custom_rules_literal(text: &str, custom_rules: &[String]) -> Option<FirewallHit> {
    let line = pattern_words(text).join(" ");
    custom_rules.iter().find_map(|rule| {
        let words = pattern_words(rule);
        (!words.is_empty() && line.contains(&words.join(" "))).then(|| {
            hit(
                "custom_rule",
                &format!("Matched custom Prod Shield rule \"{}\"", rule.trim()),
                text,
            )
        })
    })
}

/// A blocked pattern is words, not a raw piece of text: it meets the command whatever the white
/// space, the quotes, the capitals or the options between its words (`pattern_words`,
/// `words_in_order`). A pattern contained in the line as it reads (words joined by one space) also
/// hits, so `rm -rf /data` still meets `sudo rm -rf /data/x`.
fn check_custom_rules(stripped: &str, custom_rules: &[String]) -> Option<FirewallHit> {
    if custom_rules.is_empty() {
        return None;
    }
    if let Some(found) = check_custom_rules_literal(stripped, custom_rules) {
        return Some(found);
    }
    let segments: Vec<Vec<String>> = split_commands(stripped)
        .iter()
        .map(|s| {
            tokenize(s.trim())
                .iter()
                .map(|t| t.to_lowercase())
                .collect()
        })
        .collect();
    for rule in custom_rules {
        let needle = rule.trim();
        let words = pattern_words(needle);
        if words.is_empty() {
            continue;
        }
        if segments.iter().any(|t| words_in_order(&words, t)) {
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
    use alacritty_terminal::term::TermMode;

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
        firewall_check(read.as_ref(), &Pending::Settled, &[])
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
        let limited = |p, f, m| firewall_limit(p, f, m, false).is_some();
        assert!(limited(true, true, false));
        assert!(!limited(true, true, true), "marks seen");
        assert!(
            !limited(true, false, false),
            "firewall off: nothing to limit"
        );
        assert!(!limited(false, true, false), "not Production");
        assert_eq!(
            limited_badge(Some("PROD".into())).as_deref(),
            Some("PROD limited")
        );
        assert_eq!(limited_badge(None), None);
    }

    #[test]
    fn a_full_screen_program_on_a_production_pane_is_limited_with_its_own_tip() {
        // tmux, screen and editors draw on the alternate screen: nothing typed there is read.
        assert_eq!(
            firewall_limit(true, true, true, true),
            Some(Limit::FullScreen),
            "marks seen, but the screen is a full-screen program"
        );
        assert_eq!(
            firewall_limit(true, true, false, true),
            Some(Limit::FullScreen),
            "the full-screen reason wins over missing marks"
        );
        assert_eq!(
            firewall_limit(true, true, false, false),
            Some(Limit::NoMarks)
        );
        assert_eq!(firewall_limit(true, true, true, false), None);
        assert_eq!(
            firewall_limit(true, false, true, true),
            None,
            "firewall off"
        );
        assert_eq!(
            firewall_limit(false, true, true, true),
            None,
            "not Production"
        );
        assert_eq!(
            Limit::FullScreen.tip(),
            "Full-screen program: commands are not checked."
        );
        assert!(Limit::NoMarks.tip().contains("shell integration"));
        assert!(!Limit::FullScreen.tip().contains('\n'));
    }

    #[test]
    fn text_committed_through_the_input_method_is_checked_when_it_ends_a_line() {
        // Armed, visible, ends a line: checked (on the paste's road).
        assert!(commit_needs_check(true, false, "rm -rf /tmp/x\n"));
        assert!(commit_needs_check(true, false, "ls\r"));
        assert!(commit_needs_check(true, false, "a\nb"));
        // The same text is checked as a paste would be: the line itself is read.
        assert!(inspect_multiline("rm -rf /\n", &[]).is_some());
        // Ordinary composition (no line break), an unarmed pane and a password prompt are not.
        assert!(!commit_needs_check(true, false, "日本語"));
        assert!(!commit_needs_check(true, false, "rm -rf /"));
        assert!(!commit_needs_check(false, false, "rm -rf /\n"));
        assert!(!commit_needs_check(true, true, "secret\n"));
    }

    #[test]
    fn the_limited_tip_on_a_server_says_what_to_do_there() {
        let local = Limit::NoMarks.tip_for(false);
        let remote = Limit::NoMarks.tip_for(true);
        assert_eq!(local, Limit::NoMarks.tip());
        assert_ne!(local, remote);
        assert!(remote.contains("server"), "{remote}");
        assert!(remote.contains("start file"), "{remote}");
        assert!(remote.contains("Set up shell integration"), "{remote}");
        // A full-screen program is the same on both.
        assert_eq!(
            Limit::FullScreen.tip_for(true),
            Limit::FullScreen.tip_for(false)
        );
        assert!(!remote.contains('\n'));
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
        let parsed = vec!["redis-cli flushall".to_string(), "dropdb".to_string()];

        set_custom_rules(&mut s, parsed.clone());
        assert_eq!(custom_rules(&s), parsed);
        set_custom_rules(&mut s, Vec::new());
        assert!(!s.extra.contains_key(CUSTOM_RULES_KEY));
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
    fn submit_key_detection_goes_by_the_bytes_the_key_sends() {
        use crate::keys::Mods;
        let m = |ctrl, alt, shift| Mods {
            ctrl,
            alt,
            shift,
            super_key: false,
        };
        let legacy = TermMode::NONE;
        let sub = |key: &str, mods| is_submit_key(key, Some(key), mods, legacy);
        // Enter, with or without a modifier: all send CR.
        assert!(sub("enter", m(false, false, false)));
        assert!(sub("enter", m(false, false, true)));
        assert!(sub("enter", m(true, false, false)), "Ctrl+Enter sends CR");
        assert!(
            sub("enter", m(false, true, false)),
            "Alt+Enter sends ESC CR"
        );
        // Ctrl+M and Ctrl+J, with Shift too (Ctrl+Shift+M sends the same CR).
        assert!(sub("m", m(true, false, false)));
        assert!(sub("j", m(true, false, false)));
        assert!(sub("m", m(true, false, true)));
        assert!(sub("j", m(true, false, true)));
        // Ctrl+O runs the line in bash and zsh.
        assert!(sub("o", m(true, false, false)));
        // Keys that only edit or move do not.
        assert!(!sub("m", m(false, false, false)));
        assert!(!sub("c", m(true, false, false)));
        assert!(!sub("l", m(true, false, false)));
        assert!(!sub("tab", m(false, false, false)));
        assert!(!sub("up", m(false, false, false)));
        assert!(!sub("backspace", m(false, false, false)));
        // Kitty keyboard protocol: Enter is `CSI 13 u`, also with modifiers.
        let kitty = TermMode::DISAMBIGUATE_ESC_CODES;
        assert!(is_submit_key("enter", None, m(false, false, false), kitty));
        assert!(is_submit_key("enter", None, m(true, false, false), kitty));
        assert!(!is_submit_key("a", Some("a"), m(true, false, false), kitty));
        assert!(bytes_submit_line(b"\x1b[13u"));
        assert!(bytes_submit_line(b"\x1b[13;5u"));
        assert!(!bytes_submit_line(b"\x1b[130u"));
        assert!(!bytes_submit_line(b"\x1b[A"));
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
    fn the_firewall_sees_the_spellings_scrub_three_found_missing() {
        let must_hit = [
            ("rm -rf /usr/..", "rm_destructive"),
            ("rm -rf /usr/../", "rm_destructive"),
            ("rm -rf /etc/../usr/..", "rm_destructive"),
            ("rm -rf /home/user/..", "rm_destructive"),
            ("rm -rf $(pwd)/..", "rm_destructive"),
            ("rm -rf $PWD/..", "rm_destructive"),
            ("rm -rf ../..", "rm_destructive"),
            ("rm -rf a/..", "rm_destructive"),
            ("watch rm -rf /", "rm_destructive"),
            ("watch -n 5 rm -rf /", "rm_destructive"),
            ("> /dev/sda", "disk_overwrite"),
            (">/dev/sda", "disk_overwrite"),
            ("cat /dev/zero > /dev/sda", "disk_overwrite"),
            ("echo x >> /dev/nvme0n1", "disk_overwrite"),
            ("yes 2>/dev/null > /dev/vda1", "disk_overwrite"),
            ("watch 'rm -rf /'", "rm_destructive"),
            ("watch -n 2 \"rm -rf /tmp/x; rm -rf /\"", "rm_destructive"),
            ("watch --interval 5 'sudo reboot'", "host_power"),
            ("> /dev/mapper/vg0-root", "disk_overwrite"),
            ("cat /dev/zero > /dev/md0", "disk_overwrite"),
            ("echo x > /dev/loop3", "disk_overwrite"),
            ("echo x > /dev/disk/by-id/ata-DISK1", "disk_overwrite"),
            ("yes > /dev/zd0", "disk_overwrite"),
            ("echo x > /dev/sr0", "disk_overwrite"),
            ("echo x > '/dev/sda'", "disk_overwrite"),
            ("cat img | sudo tee /dev/sda", "disk_overwrite"),
            ("tee -a /dev/nvme0n1 < img", "disk_overwrite"),
            ("cp image.iso /dev/sdb", "disk_overwrite"),
            ("cp -t /dev/sdb image.iso", "disk_overwrite"),
            ("cp --target-directory=/dev/sdb image.iso", "disk_overwrite"),
            ("cp --target-directory /dev/sdb image.iso", "disk_overwrite"),
            ("cat x > /dev/nbd0", "disk_overwrite"),
            ("echo x > /dev/rbd0", "disk_overwrite"),
            ("cp img /dev/rbd0p1", "disk_overwrite"),
            ("sudo cp -f disk.img /dev/mapper/crypt", "disk_overwrite"),
            ("shred -n1 /dev/sda", "disk_wipe"),
            ("mkswap /dev/sda1", "disk_wipe"),
            ("sudo mkswap /dev/sdb", "disk_wipe"),
            ("mv / /dev/null", "mv_root"),
            ("mv /* /dev/null", "mv_root"),
            ("mv /etc /dev/null", "mv_root"),
            ("kill -9 -1", "kill_all"),
            ("kill -KILL -1", "kill_all"),
            ("sudo kill -s KILL -1", "kill_all"),
            ("kill -9 -- -1", "kill_all"),
            ("docker rm -f $(docker ps -aq)", "docker_bulk"),
            ("docker stop $(docker ps -q)", "docker_bulk"),
            (
                "docker container rm -f $(docker container ls -aq)",
                "docker_bulk",
            ),
            ("docker rmi -f `docker images -q`", "docker_bulk"),
            ("docker volume rm $(docker volume ls -q)", "docker_bulk"),
            ("redis-cli flushall", "redis_flush"),
            ("redis-cli -h db -p 6379 FLUSHDB", "redis_flush"),
            ("redis-cli -n 3 flushall async", "redis_flush"),
            ("mongo --eval 'db.dropDatabase()'", "mongo_drop"),
            ("mongosh --eval \"db.users.drop()\"", "mongo_drop"),
            ("DROP/**/TABLE users;", "sql_drop"),
            ("drop /* x */ table users", "sql_drop"),
            ("psql -c 'DROP/**/DATABASE prod'", "sql_drop"),
        ];
        let mut wrong = Vec::new();
        for (cmd, rule) in must_hit {
            match inspect_command(cmd, &[]) {
                Some(h) if h.rule == rule => {}
                other => wrong.push((cmd, rule, other.map(|h| h.rule))),
            }
        }
        assert!(wrong.is_empty(), "missed or wrong rule: {wrong:#?}");
    }

    #[test]
    fn deep_nesting_that_hides_the_new_rules_is_refused() {
        for cmd in [
            "mv / /dev/null",
            "kill -9 -1",
            "redis-cli flushall",
            "mongosh --eval 'db.dropDatabase()'",
            "watch rm -rf /",
            "mkswap /dev/sda1",
        ] {
            let deep = nested_bash(cmd, 5);
            let h = inspect_command(&deep, &[]).unwrap_or_else(|| panic!("passed: {deep}"));
            assert_eq!(h.rule, "nested_too_deep", "{cmd}");
        }
        // Nesting of a harmless command is still let through.
        assert_eq!(inspect_command(&nested_bash("echo hello", 5), &[]), None);
    }

    #[test]
    fn the_new_rules_leave_everyday_commands_alone() {
        let safe = [
            "rm -rf /usr/local/src/build",
            "rm -rf /tmp/x/..",
            "rm -rf ../build",
            "rm -rf ./a/../b",
            "rm -rf $PWD/build",
            "rm -rf $(pwd)/build",
            "watch -n 2 df -h",
            "watch ls",
            "echo hi > /dev/null",
            "cat x > /dev/stderr",
            "dd if=/dev/zero of=/dev/null count=1",
            "ls > /dev/sda1.txt",
            "echo x > /tmp/dev/sda",
            "cat /dev/sda > backup.img",
            "mkswap /tmp/swapfile",
            "grep '>' /dev/sda1",
            "echo \"x > /dev/sda\"",
            "echo 'a > /dev/sda'",
            "awk '$1 > 3' /dev/sda1",
            "cp /dev/sda backup.img",
            "cp -t /tmp /dev/sda",
            "watch echo \"rm -rf /\"",
            "watch -n5 grep 'kubectl delete' f",
            "cp a.txt /tmp/b.txt",
            "tee /tmp/out.log < /dev/sda",
            "echo x > /dev/mapper/control",
            "echo x > /dev/disk/by-id",
            "cat /dev/md0 > md0.img",
            "cat x 2> /dev/null",
            "mv * ../dir/",
            "mv /etc/hosts /etc/hosts.bak",
            "mv a /dev/null",
            "kill -9 1234",
            "kill -1 1234",
            "kill -HUP 1",
            "pkill -9 -1x",
            "docker ps -aq",
            "docker rm web",
            "docker rm -f $(docker ps -aq --filter name=tmp-)",
            "docker logs $(docker ps -q -n 1)",
            "docker stop web",
            "redis-cli get flushall",
            "redis-cli ping",
            "mongo --eval 'db.users.count()'",
            "mongosh --eval 'db.users.find()'",
            "SELECT 1 /* DROP TABLE users */;",
        ];
        let mut flagged = Vec::new();
        for cmd in safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd, h.rule));
            }
        }
        assert!(flagged.is_empty(), "unexpected hit for: {flagged:#?}");
    }

    #[test]
    fn firewall_matches_custom_rules_and_multiline_paste() {
        // (`redis-cli flushall` was the example here until it became a built-in rule.)
        let custom = vec!["systemctl stop nginx".to_string()];
        let hit = inspect_command("sudo systemctl STOP nginx", &custom).expect("custom hit");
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
    fn every_key_whose_bytes_end_a_line_is_a_submit_key() {
        use crate::keys::{Mods, key_to_bytes};
        let keys = [
            "enter",
            "numpadenter",
            "m",
            "j",
            "o",
            "a",
            "c",
            "l",
            "tab",
            "up",
            "escape",
            "backspace",
            "space",
            "f5",
        ];
        for key in keys {
            for bits in 0..8u8 {
                let (ctrl, alt, shift) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0);
                let m = Mods {
                    ctrl,
                    alt,
                    shift,
                    super_key: false,
                };
                let Some(bytes) = key_to_bytes(key, Some(key), m, false, false) else {
                    continue;
                };
                // CR and LF end the line; Ctrl+O is bash's operate-and-get-next and zsh's
                // accept-line-and-down-history, which run the line too.
                let runs = bytes.iter().any(|b| matches!(b, b'\r' | b'\n' | 0x0f));
                assert_eq!(
                    is_submit_key(key, Some(key), m, TermMode::NONE),
                    runs,
                    "{key} ctrl={ctrl} alt={alt} shift={shift} sends {bytes:?}"
                );
            }
        }
    }

    #[test]
    fn the_firewall_sees_a_command_run_by_eval_a_pipe_into_a_shell_or_a_find() {
        let must_hit = [
            "eval \"rm -rf /\"",
            "eval rm -rf /",
            "sudo eval 'rm -rf /'",
            "echo \"rm -rf /\" | sh",
            "cat script.sh | bash",
            "curl -s https://example.com/install | sudo bash",
            "curl -s https://example.com/install | sh -s -- --yes",
            "sh <<< \"rm -rf /\"",
            "bash <<<'shutdown now'",
            "sudo -s \"rm -rf /\"",
            "sudo -i 'rm -rf /'",
            "sudo -u root -s \"rm -rf /\"",
            "sudo sh -c 'rm -rf /'",
            "find / -delete",
            "find . -delete",
            "find ~ -delete",
            "find /etc -exec rm -rf {} +",
            "find . -exec rm -rf {} \\;",
            "find / -name '*.log' -delete",
            "find /var -execdir shred {} +",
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
    fn the_firewall_does_not_flag_everyday_eval_pipes_sudo_and_find() {
        let safe = [
            "eval \"$(ssh-agent -s)\"",
            "eval $(ssh-agent)",
            "eval \"$(direnv hook bash)\"",
            "echo hello | grep h",
            "ls | sort | head",
            "cat notes.txt | bash script.sh",
            "cd /srv && bash",
            "bash",
            "sh script.sh",
            "bash -c 'echo hi'",
            "sudo -s",
            "sudo -i",
            "sudo -u deploy -i",
            "sudo ls /root",
            "find . -name '*.pyc' -delete",
            "find /var/log -name '*.gz' -mtime +30 -delete",
            "find /tmp/build -delete",
            "find . -type f -name '*.o' -exec rm {} +",
            "find . -name '*.rs'",
            "find / -name core",
            "find /etc -name '*.conf' -exec grep -l foo {} +",
            "source ~/.profile",
            "echo 'use find -delete with care'",
        ];
        let mut flagged = Vec::new();
        for cmd in safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd, h.rule));
            }
        }
        assert!(flagged.is_empty(), "unexpected hit for: {flagged:#?}");
    }

    #[test]
    fn the_firewall_sees_everyday_destructive_sql_and_ignores_it_inside_quotes() {
        let must_hit = [
            "TRUNCATE users;",
            "truncate users",
            "TRUNCATE users RESTART IDENTITY CASCADE;",
            "mysql> TRUNCATE users;",
            "DROP USER app;",
            "DROP ROLE app;",
            "DROP VIEW report;",
            "DROP INDEX idx_users_email;",
            "drop table if exists users;",
            "UPDATE accounts SET active = 0;",
            "update accounts set active = 0",
            "UPDATE accounts\nSET active = 0;",
            "psql -c 'TRUNCATE users'",
            "mysql -e \"UPDATE accounts SET active = 0\"",
            "echo \"DROP TABLE x\" | psql prod",
            "BEGIN; DELETE FROM users; COMMIT;",
        ];
        let mut missed = Vec::new();
        for cmd in must_hit {
            if inspect_command(cmd, &[]).is_none() && inspect_multiline(cmd, &[]).is_none() {
                missed.push(cmd);
            }
        }
        assert!(missed.is_empty(), "no firewall hit for: {missed:#?}");

        let safe = [
            "git commit -m \"delete from cache\"",
            "grep -r \"drop table\" .",
            "echo \"truncate table later\"",
            "echo 'update the list set of rules'",
            "truncate -s 0 /var/log/app.log",
            "truncate --size=0 app.log",
            "UPDATE accounts SET active = 0 WHERE id = 1;",
            "update accounts set active = 0 where id = 1",
            "DROP is a word and so is table",
            "apt update && apt upgrade",
            "sudo apt-get update",
            "git log --grep 'drop user'",
            "TRUNCATE",
            "SELECT * FROM users;",
        ];
        let mut flagged = Vec::new();
        for cmd in safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd, h.rule));
            }
        }
        assert!(flagged.is_empty(), "unexpected hit for: {flagged:#?}");
    }

    #[test]
    fn a_blocked_pattern_matches_through_spaces_quotes_options_and_capitals() {
        let rules = vec!["redis-cli flushall".to_string(), "DROPDB".to_string()];
        let must_hit = [
            "redis-cli flushall",
            "redis-cli  flushall",
            "redis-cli\tflushall",
            "redis-cli -n 3 flushall",
            "redis-cli -h db.internal -p 6379 flushall",
            "redis-cli 'flushall'",
            "redis-cli \"FLUSHALL\"",
            "sudo redis-cli FlushAll",
            "redis-cli -h h:6379 flushall # nightly",
            "dropdb prod",
            "sudo -u postgres dropdb 'prod'",
        ];
        let mut missed = Vec::new();
        for cmd in must_hit {
            if inspect_command(cmd, &rules).is_none() {
                missed.push(cmd);
            }
        }
        assert!(missed.is_empty(), "no custom-rule hit for: {missed:#?}");

        let near_misses = [
            "redis-cli get flushall_count",
            "redis-cli get key flushall",
            "redis-cli info",
            "echo flushall",
            "redis-cli; flushall",
            "ls",
        ];
        let mut flagged = Vec::new();
        for cmd in near_misses {
            if inspect_command(cmd, &rules).is_some() {
                flagged.push(cmd);
            }
        }
        assert!(
            flagged.is_empty(),
            "unexpected custom-rule hit: {flagged:#?}"
        );

        // A capital outside ASCII folds too.
        let accented = vec!["Écrire".to_string()];
        assert!(inspect_command("echo écrire", &accented).is_some());
    }

    #[test]
    fn a_blocked_pattern_still_hits_the_command_behind_a_prompt() {
        let rules = vec!["flushall".to_string()];
        assert!(inspect_command("user@prod-db:~$ redis-cli FLUSHALL", &rules).is_some());
        assert!(inspect_command("user@prod-db:~$ ls", &rules).is_none());
    }

    #[test]
    fn the_firewall_sees_powershell_and_cmd_destruction() {
        let must_hit = [
            "Remove-Item -Recurse -Force C:\\",
            "Remove-Item C:\\data -Recurse -Force",
            "remove-item -r -fo D:\\backups",
            "ri -Recurse -Force C:\\Windows\\Temp\\*",
            "rd /s /q C:\\data",
            "rmdir /S /Q D:\\",
            "del /s /q C:\\*",
            "erase /f /s /q C:\\logs",
            "Stop-Computer",
            "Restart-Computer -Force",
            "Format-Volume -DriveLetter D",
            "format D:",
            "Clear-Disk -Number 1 -RemoveData",
            "PS C:\\> Remove-Item -Recurse -Force C:\\",
        ];
        let mut missed = Vec::new();
        for cmd in must_hit {
            if inspect_command(cmd, &[]).is_none() {
                missed.push(cmd);
            }
        }
        assert!(missed.is_empty(), "no firewall hit for: {missed:#?}");

        let safe = [
            "Get-ChildItem C:\\",
            "dir C:\\ /s",
            "Remove-Item .\\build -Recurse -Force",
            "Remove-Item old.txt",
            "Remove-Item -Recurse build",
            "del notes.txt",
            "del /q build\\*",
            "rd /s /q build",
            "rmdir empty-dir",
            "Get-Process | Stop-Process -Name notepad",
            "format-table",
            "Get-Volume",
            "PS C:\\Users\\me> Get-Date",
        ];
        let mut flagged = Vec::new();
        for cmd in safe {
            if let Some(h) = inspect_command(cmd, &[]) {
                flagged.push((cmd, h.rule));
            }
        }
        assert!(flagged.is_empty(), "unexpected hit for: {flagged:#?}");
    }

    #[test]
    fn the_pane_remembers_what_it_typed_until_the_line_ends() {
        let mut line = TypedLine::default();
        let (t0, later) = (10, 20);
        // Typed but not shown yet: the typed text is checked as well as the screen.
        line.typed(b"rm -rf /", t0, 0);
        assert_eq!(line.pending(0, later), Pending::Text("rm -rf /".into()));
        // The same once the echo arrived: still the text (checking it twice costs nothing).
        assert_eq!(line.pending(1, later), Pending::Text("rm -rf /".into()));
        // Backspace edits it, Ctrl+U, Ctrl+C and Ctrl+D empty it, Enter ends it.
        line.typed(b"\x7f", t0, 0);
        assert_eq!(line.pending(0, later), Pending::Text("rm -rf ".into()));
        line.typed(b"\x15", t0, 0);
        assert_eq!(line.pending(0, later), Pending::Settled);
        for end in [&b"\x03"[..], b"\x04", b"\r"] {
            line.typed(b"ls -l", t0, 0);
            line.typed(end, t0, 0);
            assert_eq!(line.pending(0, later), Pending::Settled, "{end:?}");
        }
        // Several writes make one line, and a UTF-8 character is one.
        line.typed("echo é".as_bytes(), t0, 0);
        line.typed(b" ok", t0, 0);
        assert_eq!(line.pending(0, later), Pending::Text("echo é ok".into()));
    }

    #[test]
    fn keys_the_record_cannot_follow_are_unknown_until_they_show_or_the_line_ends() {
        for edit in [
            &b"\x1b[A"[..], // history
            b"\t",          // completion
            b"\x1b[D",      // cursor left
            b"\x01",        // Ctrl+A
            b"\x1bb",       // Alt+B
        ] {
            let mut line = TypedLine::default();
            line.typed(b"rm -rf ", 100, 0);
            line.typed(edit, 200, 0);
            // Nothing shown since the last key, just now: the screen may be behind.
            assert_eq!(line.pending(0, 300), Pending::Unknown, "{edit:?}");
            // An output batch was shown after it: the screen has caught up.
            assert_eq!(line.pending(1, 300), Pending::Settled, "{edit:?}");
            // Long ago, with nothing shown: nothing more is coming.
            assert_eq!(
                line.pending(0, 200 + ECHO_GRACE_NS + 1),
                Pending::Settled,
                "{edit:?}"
            );
            // The line ends: the record is exact again.
            line.typed(b"\r", 400, 1);
            line.typed(b"ls", 401, 1);
            assert_eq!(line.pending(1, 402), Pending::Text("ls".into()), "{edit:?}");
        }
        // Up, Up, Enter on a slow link: the echo of the first Up arrives (one batch) while the
        // second is still on its way. One batch does not clear two keys.
        let mut line = TypedLine::default();
        line.typed(b"\x1b[A", 100, 5);
        line.typed(b"\x1b[A", 110, 5);
        assert_eq!(line.pending(5, 120), Pending::Unknown);
        assert_eq!(
            line.pending(6, 120),
            Pending::Unknown,
            "one batch, two keys"
        );
        assert_eq!(line.pending(7, 120), Pending::Settled);
        // The Kitty keyboard protocol's Enter ends the line too; other CSI-u keys do not follow.
        let mut line = TypedLine::default();
        line.typed(b"reboot", 1, 0);
        line.typed(b"\x1b[13u", 2, 0);
        assert_eq!(line.pending(0, 3), Pending::Settled);
        line.typed(b"rm", 4, 0);
        line.typed(b"\x1b[97;5u", 5, 0);
        assert_eq!(line.pending(0, 6), Pending::Unknown);
    }

    #[test]
    fn a_late_key_the_record_cannot_follow_does_not_inherit_old_credit() {
        // Tab at batch 0; ordinary typing while batches come; once settled, a second Tab does not
        // inherit the earlier batches as credit.
        let mut line = TypedLine::default();
        line.typed(b"cd ", 100, 0);
        line.typed(b"\t", 101, 0);
        line.typed(b"x", 102, 1);
        assert_eq!(
            line.pending(3, 103),
            Pending::Settled,
            "Tab and x are shown"
        );
        line.typed(b"\t", 104, 3);
        assert_eq!(line.pending(3, 105), Pending::Unknown);
        assert_eq!(line.pending(4, 105), Pending::Settled);
    }

    #[test]
    fn printable_keys_after_inexact_key_stay_unknown_until_echoed() {
        for edit in [&b"\t"[..], b"\x1b[A"] {
            let mut line = TypedLine::default();
            line.typed(b"ls", 100, 0);
            line.typed(edit, 101, 0);
            // Remote echo batch arrives for the Tab/arrow key.
            assert_eq!(line.pending(1, 102), Pending::Settled, "{edit:?}");
            // Printable characters typed after an inexact key cannot be merged into exact text
            // and must stay Unknown until enough echo batches arrive.
            let suffix = b"; rm -rf /";
            line.typed(suffix, 103, 1);
            assert_eq!(line.pending(1, 104), Pending::Unknown, "{edit:?}");
            assert_eq!(
                line.pending(suffix.len() as u64, 104),
                Pending::Unknown,
                "{edit:?}"
            );
            assert_eq!(
                line.pending(1 + suffix.len() as u64, 104),
                Pending::Settled,
                "{edit:?}"
            );
        }
    }

    #[test]
    fn backspace_after_inexact_key_stays_unknown_until_echoed() {
        for bs in [&b"\x7f"[..], b"\x08"] {
            let mut line = TypedLine::default();
            line.typed(b"ls", 100, 0);
            line.typed(b"\t", 101, 0);
            assert_eq!(line.pending(1, 102), Pending::Settled, "{bs:?}");
            line.typed(bs, 103, 1);
            assert_eq!(line.pending(1, 104), Pending::Unknown, "{bs:?}");
            assert_eq!(line.pending(2, 104), Pending::Settled, "{bs:?}");
        }
    }

    #[test]
    fn overflowing_typed_line_cap_reports_unknown_until_echoed() {
        let mut line = TypedLine::default();
        let exact_fill = vec![b'a'; TYPED_LINE_CAP];
        line.typed(&exact_fill, 100, 0);
        assert!(matches!(
            line.pending(0, 101),
            Pending::Text(ref t) if t.len() == TYPED_LINE_CAP
        ));
        // Crossing TYPED_LINE_CAP drops exact tracking and marks an un-echoed inexact key.
        line.typed(b"b", 102, 0);
        assert_eq!(line.pending(0, 103), Pending::Unknown);
        assert_eq!(line.pending(1, 103), Pending::Settled);
    }

    #[test]
    fn custom_patterns_other_than_the_prompt_text_still_run_on_the_whole_line() {
        let rules = vec!["/var/lib/mysql".to_string(), "flushall".to_string()];
        assert!(inspect_command("root@db:/var/lib/mysql# ls", &rules).is_none());
        // One rule is the prompt, the other is in the command: the second still hits.
        assert!(inspect_command("root@db:/var/lib/mysql# redis-cli flushall", &rules).is_some());
        // Trailing spaces after the prompt do not hide it.
        assert!(inspect_command("root@db:/var/lib/mysql#   ls   ", &rules).is_none());
    }

    #[test]
    fn nothing_typed_while_the_terminal_does_not_echo_is_recorded() {
        let mut line = TypedLine::default();
        line.input(b"ls", 1, 0, false);
        assert_eq!(line.pending(0, 2), Pending::Text("ls".into()));
        // A password prompt: the record is dropped and the password never enters it.
        line.input(b"hunter2", 3, 0, true);
        assert_eq!(line.pending(0, 4), Pending::Settled);
        line.input(b"hunter2\r", 5, 0, true);
        assert_eq!(line.pending(0, 6), Pending::Settled);
        // Echo is back: recording resumes from an empty line.
        line.input(b"id", 7, 0, false);
        assert_eq!(line.pending(0, 8), Pending::Text("id".into()));
        // Unknown keys before the prompt do not survive it either.
        line.input(b"\x1b[A", 9, 0, false);
        line.input(b"x", 10, 0, true);
        assert_eq!(line.pending(0, 11), Pending::Settled);
    }

    #[test]
    fn the_wording_of_the_question_says_why_it_asks() {
        let (title, message) = block_wording("line_too_long", 1);
        assert_eq!(title, "Run this line?");
        assert_eq!(message, "Prod Shield could not read the whole line.");
        let (title, message) = block_wording("echo_pending", 3);
        assert_eq!(title, "Run this line?");
        assert!(message.starts_with("The screen has not caught up"));
        for rule in ["line_too_long", "echo_pending"] {
            let (t, m) = block_wording(rule, 2);
            assert!(
                !t.contains("destructive") && !m.contains("blocked"),
                "{rule}"
            );
            assert!(!m.contains('\n'));
        }
        let (title, message) = block_wording("rm_destructive", 1);
        assert!(title.contains("destructive") && message.contains("blocked"));
        assert!(block_wording("rm_destructive", 4).1.contains("4 panes"));
    }

    #[test]
    fn a_bracketed_paste_is_typed_text_and_a_marker_is_not_a_key() {
        let mut line = TypedLine::default();
        line.typed(b"\x1b[200~rm -rf /\x1b[201~", 1, 0);
        assert_eq!(line.pending(0, 2), Pending::Text("rm -rf /".into()));
        // A line break inside a bracketed paste is text, not a submit.
        let mut line = TypedLine::default();
        line.typed(b"\x1b[200~echo a\necho b\x1b[201~", 1, 0);
        assert_eq!(line.pending(0, 2), Pending::Text("echo a\necho b".into()));
        // A very long line is not kept: it is not followed any more, and stays unknown while
        // echo may still be in flight.
        let mut line = TypedLine::default();
        line.typed("a".repeat(5000).as_bytes(), 1, 0);
        assert_eq!(line.pending(0, 3), Pending::Unknown);
        assert_eq!(line.pending(2, 1 + ECHO_GRACE_NS + 1), Pending::Settled);
    }

    #[test]
    fn a_modified_function_key_is_not_a_kitty_enter() {
        assert!(bytes_submit_line(b"\x1b[13u"));
        assert!(bytes_submit_line(b"\x1b[13;2u"));
        assert!(bytes_submit_line(b"\x1b[13;5:1u"));
        assert!(!bytes_submit_line(b"\x1b[13;2~"), "Shift+F3");
        assert!(!bytes_submit_line(b"\x1b[13~"), "F3");
        assert!(!bytes_submit_line(b"\x1b[13;2A"));
        assert!(!bytes_submit_line(b"\x1b[13"));
        assert!(!bytes_submit_line(b"\x1b[130u"));
    }

    #[test]
    fn sql_behind_a_wrapper_or_a_remote_shell_is_still_sql() {
        let must_hit = [
            "docker exec db psql -c \"DROP TABLE x\"",
            "kubectl exec pod -- psql -c \"TRUNCATE users\"",
            "echo \"drop table x\" | docker exec -i db psql",
            "ssh h 'mysql -e \"delete from t\"'",
            "sudo -u postgres psql -c 'TRUNCATE users;'",
            "TRUNCATE x -- note",
            "truncate x",
        ];
        let mut missed = Vec::new();
        for cmd in must_hit {
            if inspect_command(cmd, &[]).is_none() {
                missed.push(cmd);
            }
        }
        assert!(missed.is_empty(), "no firewall hit for: {missed:#?}");
        for safe in [
            "git commit -m \"delete from cache\"",
            "git commit -m \"drop table in mysql\"",
            "git commit -m 'psql: delete from x'",
            "ssh h 'ls -la'",
            "docker exec db ls",
            "ssh h 'ls -la'",
            "kubectl exec pod -- truncate -s 0 /var/log/app.log",
            "truncate -s 0 app.log",
        ] {
            assert!(inspect_command(safe, &[]).is_none(), "{safe}");
        }
    }

    #[test]
    fn a_blocked_pattern_that_is_the_prompt_text_does_not_ask_on_every_enter() {
        let rules = vec!["/var/lib/mysql".to_string()];
        // A pane without prompt marks: the prompt shows the working directory.
        assert!(inspect_command("root@db:/var/lib/mysql# ls", &rules).is_none());
        assert!(inspect_command("root@db:/var/lib/mysql# du -sh .", &rules).is_none());
        // The same pattern in the command still hits.
        assert!(inspect_command("root@db:/tmp# rm -r /var/lib/mysql", &rules).is_some());
        assert!(inspect_command("root@db:/var/lib/mysql# cat /var/lib/mysql/x", &rules).is_some());
        // The A1g-7 case: the strip took the head of the command along with a `:`.
        let rules = vec!["redis-cli flushall".to_string()];
        assert!(inspect_command("redis-cli -h h:6379 flushall # nightly", &rules).is_some());
    }

    fn a_read(text: &str, cut: bool) -> crate::shell_state::InputRead {
        crate::shell_state::InputRead {
            text: text.to_string(),
            candidates: vec![text.to_string()],
            marked: true,
            cut,
        }
    }

    #[test]
    fn the_check_sees_keys_typed_but_not_yet_on_the_screen() {
        // The screen still shows `rm -rf` (the echo of the target is on its way).
        let read = a_read("rm -rf", false);
        assert!(firewall_check(Some(&read), &Pending::Settled, &[]).is_none());
        let typed = Pending::Text("rm -rf /".into());
        let (text, hit) = firewall_check(Some(&read), &typed, &[]).expect("blocked");
        assert_eq!(text, "rm -rf /");
        assert_eq!(hit.rule, "rm_destructive");
        // Typed text that is harmless adds nothing.
        let ok = Pending::Text("ls -la".into());
        assert!(firewall_check(Some(&a_read("ls", false)), &ok, &[]).is_none());
        // Edits the record cannot follow, not shown yet: ask.
        let (_, hit) = firewall_check(Some(&read), &Pending::Unknown, &[]).expect("asks");
        assert_eq!(hit.rule, "echo_pending");
        // Nothing read at all (hidden input, alternate screen): never inspected.
        assert!(firewall_check(None, &typed, &[]).is_none());
        assert!(firewall_check(None, &Pending::Unknown, &[]).is_none());
    }

    #[test]
    fn a_line_that_was_cut_is_asked_about_not_checked_in_part() {
        let cut = a_read("echo hello # padding", true);
        let (_, hit) = firewall_check(Some(&cut), &Pending::Settled, &[]).expect("asks");
        assert_eq!(hit.rule, "line_too_long");
        // A real hit in the part that was read is reported as that hit.
        let (_, hit) =
            firewall_check(Some(&a_read("rm -rf /", true)), &Pending::Settled, &[]).expect("hit");
        assert_eq!(hit.rule, "rm_destructive");
        assert!(firewall_check(Some(&a_read("ls", false)), &Pending::Settled, &[]).is_none());
    }

    #[test]
    fn a_paste_is_checked_together_with_what_is_already_typed() {
        let typed = vec!["rm -rf ".to_string()];
        // The paste alone is harmless; with the typed prefix it is `rm -rf /`.
        assert!(inspect_multiline("/\n", &[]).is_none());
        assert!(inspect_paste(&typed, "/\n", &[]).is_some());
        assert!(inspect_paste(&["DELETE FROM users".to_string()], ";\n", &[]).is_some());
        assert!(inspect_paste(&["$ rm -rf ".to_string()], "/\n", &[]).is_some());
        // A line break first: the typed line itself runs.
        assert!(inspect_paste(&["rm -rf /".to_string()], "\n", &[]).is_some());
        // Harmless combinations, no prefix, a blank prefix.
        assert!(inspect_paste(&typed, "build/\n", &[]).is_none());
        assert!(inspect_paste(&["ls ".to_string()], "-la\n", &[]).is_none());
        assert!(inspect_paste(&[], "ls\n", &[]).is_none());
        assert!(inspect_paste(&["  ".to_string()], "ls\n", &[]).is_none());
        // The paste's own findings still count.
        assert!(inspect_paste(&[], "echo hi\nreboot\n", &[]).is_some());
    }

    #[test]
    fn the_stored_list_keeps_what_the_reader_cannot_use() {
        let mut s = AppSettings::default();
        let long = "x".repeat(MAX_CUSTOM_RULE_CHARS + 50);
        let mut stored: Vec<serde_json::Value> = vec![
            "redis-cli flushall".into(),
            long.clone().into(),
            "tab\there".into(),
            "  ".into(),
            serde_json::Value::Null,
        ];
        stored.extend((0..70).map(|i| serde_json::Value::from(format!("rule {i}"))));
        s.extra.insert(
            CUSTOM_RULES_KEY.to_string(),
            serde_json::Value::Array(stored),
        );
        // The reader skips the long and the control-character entry and stops at 64.
        let used = custom_rules(&s);
        assert_eq!(used.len(), MAX_CUSTOM_RULES);
        assert!(!used.contains(&long));
        // The editor is opened with every entry that was stored (blank and non-text ones are
        // not entries), so nothing is deleted until the user sees the limit it breaks.
        let shown = stored_custom_rules(&s);
        assert_eq!(shown.len(), 3 + 70);
        assert!(shown.contains(&long));
        assert!(shown.contains(&"tab\there".to_string()));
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
