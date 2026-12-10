//! Safe tmux control-mode command encoders.
//!
//! Every encoder formats only typed integer identifiers, hex bytes, or fixed tmux keywords so
//! user input can never inject newlines, shell quotes, or additional tmux commands.

use std::fmt::Write as _;

use super::layout::TmuxSplitAxis;
use super::{MAX_SEND_KEYS_CHUNK_BYTES, TmuxPaneId, TmuxSessionId, TmuxWindowId};

/// Encodes arbitrary bytes for `pane` into one or more `send-keys -H -t %<id> xx yy ...`
/// commands, each carrying at most [`MAX_SEND_KEYS_CHUNK_BYTES`] bytes.
///
/// Returns an empty vector when `data` is empty.
pub fn encode_send_keys_hex(pane: TmuxPaneId, data: &[u8]) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }

    let mut commands = Vec::with_capacity(data.len().div_ceil(MAX_SEND_KEYS_CHUNK_BYTES));
    for chunk in data.chunks(MAX_SEND_KEYS_CHUNK_BYTES) {
        // Reserve enough space for "send-keys -H -t %<id>" + " xx" per byte.
        let mut cmd = String::with_capacity(28 + chunk.len() * 3);
        let _ = write!(cmd, "send-keys -H -t {pane}");
        for &b in chunk {
            let _ = write!(cmd, " {b:02x}");
        }
        commands.push(cmd);
    }
    commands
}

/// Encodes `refresh-client -C <cols>x<rows>` (clamping dimensions to at least `1x1`).
pub fn encode_refresh_client_size(cols: u16, rows: u16) -> String {
    let cols = cols.max(1);
    let rows = rows.max(1);
    format!("refresh-client -C {cols}x{rows}")
}

/// Encodes `refresh-client -C @<id>:<cols>x<rows>` for per-window sizing in tmux 3.2+
/// (clamping dimensions to at least `1x1`).
pub fn encode_refresh_window_size(window: TmuxWindowId, cols: u16, rows: u16) -> String {
    let cols = cols.max(1);
    let rows = rows.max(1);
    format!("refresh-client -C {window}:{cols}x{rows}")
}

/// Encodes `refresh-client -f <flags>` for control-mode flow control (`pause-after`) and
/// read-only mode (`read-only` / `!read-only`).
pub fn encode_refresh_client_flags(pause_after_secs: Option<u32>, read_only: bool) -> String {
    let ro_flag = if read_only { "read-only" } else { "!read-only" };
    match pause_after_secs {
        Some(secs) => format!("refresh-client -f pause-after={secs},{ro_flag}"),
        None => format!("refresh-client -f {ro_flag}"),
    }
}

/// Encodes the format subscription that reports the session's window order: tmux sends no
/// notice for `swap-window`, but evaluates this format about once a second and sends
/// `%subscription-changed` when its text changes (tmux 3.2+; older tmux answers `%error`). The
/// format must stay quoted: unquoted, tmux's command parser rejects the `#{`.
pub fn encode_subscribe_window_order() -> String {
    String::from(SUBSCRIBE_WINDOW_ORDER)
}

/// The subscription name used by [`encode_subscribe_window_order`].
pub const WINDOW_ORDER_SUBSCRIPTION: &str = "nekoterm-order";

const SUBSCRIBE_WINDOW_ORDER: &str =
    r##"refresh-client -B "nekoterm-order::#{W:#{window_id}.#{window_index} }""##;

/// Encodes `refresh-client -A %<id>:continue` to resume output for a paused pane.
pub fn encode_continue_pane(pane: TmuxPaneId) -> String {
    format!("refresh-client -A {pane}:continue")
}

/// Encodes a machine-parseable `list-windows` query returning window ID, active flag, layout,
/// and window name (last, so spaces in window names remain unambiguous).
pub fn encode_list_windows() -> String {
    String::from(
        r##"list-windows -F "#{window_id} #{window_active} #{window_index} #{window_layout} #{window_name}""##,
    )
}

/// Encodes `capture-pane` to dump the visible pane (plus `history_lines` of scrollback) to the
/// control-mode command response stream with ANSI style escapes preserved and non-printable bytes
/// (including ESC) octal-escaped (`-C`).
///
/// `history_lines` is clamped to `i32::MAX` so `-S -<n>` never overflows tmux's signed line offset.
pub fn encode_capture_pane(pane: TmuxPaneId, history_lines: u32) -> String {
    let history_lines = history_lines.min(i32::MAX as u32);
    if history_lines == 0 {
        format!("capture-pane -p -e -C -t {pane} -S 0")
    } else {
        format!("capture-pane -p -e -C -t {pane} -S -{history_lines}")
    }
}

/// Encodes a `display-message` query for a pane's cursor column and row (0-based, within the
/// visible screen) and its height, answered as one line: `<x> <y> <height>`. `capture-pane`
/// drops trailing blanks, so a prompt's last space is not in it: a copy made from the capture
/// needs the cursor from tmux, not from where the captured text ends.
pub fn encode_pane_cursor(pane: TmuxPaneId) -> String {
    format!(r##"display-message -p -t {pane} "#{{cursor_x}} #{{cursor_y}} #{{pane_height}}""##)
}

/// Encodes `new-window`.
pub fn encode_new_window() -> String {
    String::from("new-window")
}

/// Encodes `split-window -h|-v -t %<id>`.
pub fn encode_split_window(pane: TmuxPaneId, axis: TmuxSplitAxis) -> String {
    let flag = match axis {
        TmuxSplitAxis::Horizontal => "-h",
        TmuxSplitAxis::Vertical => "-v",
    };
    format!("split-window {flag} -t {pane}")
}

/// Encodes `kill-pane -t %<id>`.
pub fn encode_kill_pane(pane: TmuxPaneId) -> String {
    format!("kill-pane -t {pane}")
}

/// Encodes `select-window -t @<id>`.
pub fn encode_select_window(window: TmuxWindowId) -> String {
    format!("select-window -t {window}")
}

/// Encodes `detach-client`.
pub fn encode_detach_client() -> String {
    String::from("detach-client")
}

/// Longest name (in characters) the rename encoders pass on; the rest is cut.
pub const MAX_RENAME_CHARS: usize = 200;

/// A user-typed name as one tmux argument, or None when nothing printable is left.
///
/// Control characters (a newline would end the control-mode command line) are removed and the
/// name is cut to [`MAX_RENAME_CHARS`]. tmux expands formats in the new name of `rename-window` and
/// `rename-session`, so `#` is doubled (`##` is a literal `#`). The result is single-quoted: tmux's
/// parser takes everything inside single quotes literally (no `$`, `~`, `;`, `{` or `\`), and a
/// single quote is written as `'"'"'` (adjacent quoted parts join into one argument, as in a shell).
pub fn quote_name_argument(name: &str) -> Option<String> {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_RENAME_CHARS)
        .collect();
    if clean.trim().is_empty() {
        return None;
    }
    let mut out = String::with_capacity(clean.len() + 2);
    out.push('\'');
    for c in clean.chars() {
        match c {
            '\'' => out.push_str("'\"'\"'"),
            '#' => out.push_str("##"),
            c => out.push(c),
        }
    }
    out.push('\'');
    Some(out)
}

/// Encodes `rename-window -t @<id> '<name>'`, or None for a name with nothing printable
/// ([`quote_name_argument`]). A manual name turns tmux's `automatic-rename` off for the window.
pub fn encode_rename_window(window: TmuxWindowId, name: &str) -> Option<String> {
    quote_name_argument(name).map(|q| format!("rename-window -t {window} -- {q}"))
}

/// Encodes `set-window-option -t @<id> automatic-rename on`: tmux names the window after the
/// program running in it again.
pub fn encode_automatic_rename(window: TmuxWindowId) -> String {
    format!("set-window-option -t {window} automatic-rename on")
}

/// Encodes `rename-session -t '$<id>' '<name>'`, or None for a name with nothing printable. The
/// target is quoted so tmux does not read `$<id>` as an environment variable.
pub fn encode_rename_session(session: TmuxSessionId, name: &str) -> Option<String> {
    quote_name_argument(name).map(|q| format!("rename-session -t '{session}' -- {q}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_encoders_quote_the_name_as_one_literal_argument() {
        let w = TmuxWindowId(3);
        assert_eq!(
            encode_rename_window(w, "logs").as_deref(),
            Some("rename-window -t @3 -- 'logs'")
        );
        // Quotes, formats, separators, variables and braces stay literal (the same quoting,
        // sent to tmux 3.5a, named the window exactly `a #{x} b'c; $HOME ~ {y}`).
        assert_eq!(
            encode_rename_window(w, "a #{x} b'c; $HOME ~ {y}").as_deref(),
            Some("rename-window -t @3 -- 'a ##{x} b'\"'\"'c; $HOME ~ {y}'")
        );
        // A newline would end the command line: control characters are dropped.
        assert_eq!(
            encode_rename_window(w, "one\ntwo\r\x1b[0m").as_deref(),
            Some("rename-window -t @3 -- 'onetwo[0m'")
        );
        // A name starting with `-` is not read as a flag (`--`; tmux 3.5a refused `'-x y'` with
        // "unknown flag -x" without it).
        assert_eq!(
            encode_rename_window(w, "-x y").as_deref(),
            Some("rename-window -t @3 -- '-x y'")
        );
        assert_eq!(encode_rename_window(w, ""), None);
        assert_eq!(encode_rename_window(w, " \n\t "), None);
        let long = "x".repeat(MAX_RENAME_CHARS + 50);
        let cmd = encode_rename_window(w, &long).unwrap_or_default();
        assert_eq!(cmd.matches('x').count(), MAX_RENAME_CHARS);
        assert_eq!(
            encode_automatic_rename(w),
            "set-window-option -t @3 automatic-rename on"
        );
        assert_eq!(
            encode_rename_session(TmuxSessionId(5), "work").as_deref(),
            Some("rename-session -t '$5' -- 'work'")
        );
        assert_eq!(encode_rename_session(TmuxSessionId(5), "\n"), None);
    }

    #[test]
    fn send_keys_hex_chunks_safely() {
        let pane = TmuxPaneId(7);

        // Empty produces no commands.
        assert!(encode_send_keys_hex(pane, b"").is_empty());

        // Single byte.
        assert_eq!(
            encode_send_keys_hex(pane, b"\x00"),
            vec!["send-keys -H -t %7 00"]
        );

        // Arbitrary binary, UTF-8, quotes, semicolons, and newlines never inject into tmux syntax.
        let mut hostile = "echo hi; kill-server\r\n\"'\\$(rm -rf /)\u{1f431}\x00"
            .as_bytes()
            .to_vec();
        hostile.push(0xff);
        let cmds = encode_send_keys_hex(pane, &hostile);
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].starts_with("send-keys -H -t %7 "));
        assert!(!cmds[0].contains('\n'));
        assert!(!cmds[0].contains('\r'));
        assert!(!cmds[0].contains(';'));
        assert!(!cmds[0].contains('"'));

        // Exact 256-byte boundary -> 1 command.
        let exact: Vec<u8> = (0u8..=255u8).collect();
        let exact_cmds = encode_send_keys_hex(pane, &exact);
        assert_eq!(exact_cmds.len(), 1);
        assert_eq!(exact_cmds[0].split_ascii_whitespace().count(), 4 + 256);

        // 600 bytes -> 3 commands: 256 + 256 + 88 bytes.
        let big = vec![0xab; 600];
        let big_cmds = encode_send_keys_hex(pane, &big);
        assert_eq!(big_cmds.len(), 3);
        assert_eq!(big_cmds[0].split_ascii_whitespace().count(), 4 + 256);
        assert_eq!(big_cmds[1].split_ascii_whitespace().count(), 4 + 256);
        assert_eq!(big_cmds[2].split_ascii_whitespace().count(), 4 + 88);
    }

    #[test]
    fn encodes_all_control_commands() {
        assert_eq!(
            encode_refresh_client_size(120, 40),
            "refresh-client -C 120x40"
        );
        assert_eq!(encode_refresh_client_size(0, 0), "refresh-client -C 1x1");
        assert_eq!(
            encode_refresh_window_size(TmuxWindowId(3), 100, 30),
            "refresh-client -C @3:100x30"
        );
        assert_eq!(
            encode_refresh_window_size(TmuxWindowId(3), 0, 5),
            "refresh-client -C @3:1x5"
        );
        assert_eq!(
            encode_refresh_client_flags(Some(5), false),
            "refresh-client -f pause-after=5,!read-only"
        );
        assert_eq!(
            encode_refresh_client_flags(Some(10), true),
            "refresh-client -f pause-after=10,read-only"
        );
        assert_eq!(
            encode_refresh_client_flags(None, true),
            "refresh-client -f read-only"
        );
        assert_eq!(
            encode_refresh_client_flags(None, false),
            "refresh-client -f !read-only"
        );
        assert_eq!(
            encode_subscribe_window_order(),
            r##"refresh-client -B "nekoterm-order::#{W:#{window_id}.#{window_index} }""##
        );
        assert_eq!(
            encode_continue_pane(TmuxPaneId(2)),
            "refresh-client -A %2:continue"
        );
        assert_eq!(
            encode_list_windows(),
            r##"list-windows -F "#{window_id} #{window_active} #{window_index} #{window_layout} #{window_name}""##
        );
        assert_eq!(
            encode_capture_pane(TmuxPaneId(4), 0),
            "capture-pane -p -e -C -t %4 -S 0"
        );
        assert_eq!(
            encode_capture_pane(TmuxPaneId(4), 2000),
            "capture-pane -p -e -C -t %4 -S -2000"
        );
        assert_eq!(
            encode_capture_pane(TmuxPaneId(4), u32::MAX),
            format!("capture-pane -p -e -C -t %4 -S -{}", i32::MAX)
        );
        assert_eq!(
            encode_pane_cursor(TmuxPaneId(4)),
            r##"display-message -p -t %4 "#{cursor_x} #{cursor_y} #{pane_height}""##
        );
        assert_eq!(encode_new_window(), "new-window");
        assert_eq!(
            encode_split_window(TmuxPaneId(1), TmuxSplitAxis::Horizontal),
            "split-window -h -t %1"
        );
        assert_eq!(
            encode_split_window(TmuxPaneId(1), TmuxSplitAxis::Vertical),
            "split-window -v -t %1"
        );
        assert_eq!(encode_kill_pane(TmuxPaneId(9)), "kill-pane -t %9");
        assert_eq!(encode_select_window(TmuxWindowId(5)), "select-window -t @5");
        assert_eq!(encode_detach_client(), "detach-client");
    }
}
