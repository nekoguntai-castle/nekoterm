//! Remote folder bookmarks ("pinned paths") helpers and chip strip for [`super::FilesView`].
//!
//! Private sessions never map to a host key (`pin_host_key_for` returns `None`), so pins are
//! never read or written for Private tabs.

use gpui::{
    AnyElement, App, ClickEvent, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, StatefulInteractiveElement, Styled, Window, div, px,
};
use nekoterm_store::PinnedPath;
use nekoterm_store::pinned_paths::{
    host_key_for_bookmark, host_key_for_target, normalize_path, validate_host_key,
};

use crate::files::model::path_text;
use crate::files_toggle::HostKey;
use crate::ui::display::display_text;
use crate::ui::palette::{Palette, hsla};
use crate::ui::tooltip::tooltip;

/// Maximum displayed label length for a pinned folder chip.
const MAX_CHIP_LABEL_CHARS: usize = 32;

/// Convert a Files-toggle [`HostKey`] into the store's canonical pinned-path `host_key`.
///
/// Returns `None` for Private sessions (so they never read or write persisted pins) or if
/// the host key fails store validation.
pub fn pin_host_key_for(host_key: &HostKey) -> Option<String> {
    let key = match host_key {
        HostKey::Bookmark(id) => host_key_for_bookmark(id),
        HostKey::Target {
            user,
            host,
            port,
            private,
        } => {
            if *private {
                return None;
            }
            host_key_for_target(user, host, *port)
        }
    };
    validate_host_key(&key).ok().map(|_| key)
}

/// Normalize a remote UTF-8 path string using the store's canonical rules.
pub fn normalize_remote_path(raw: &str) -> Option<String> {
    normalize_path(raw).ok()
}

/// Convert raw remote CWD bytes into a validated, normalized UTF-8 path string suitable for
/// pinning and pin-matching. Non-UTF-8 or empty paths return `None`.
pub fn cwd_string(cwd: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(cwd).ok()?;
    normalize_remote_path(s)
}

/// Return the matching [`PinnedPath`] if `cwd` (after normalization) is currently pinned.
pub fn is_current_pinned<'a>(pins: &'a [PinnedPath], cwd: &str) -> Option<&'a PinnedPath> {
    let norm = normalize_remote_path(cwd)?;
    pins.iter().find(|p| p.path == norm)
}

/// Sanitized short label for a pinned folder chip or menu entry: the user's custom label if
/// non-empty, otherwise the last path segment (or `"/"` for root).
pub fn display_label(pin: &PinnedPath) -> String {
    let raw = if !pin.label.trim().is_empty() {
        pin.label.trim()
    } else if pin.path == "/" {
        "/"
    } else {
        pin.path
            .rsplit('/')
            .find(|seg| !seg.is_empty())
            .unwrap_or(&pin.path)
    };
    let clean = display_text(raw, MAX_CHIP_LABEL_CHARS);
    if clean.is_empty() {
        "/".to_string()
    } else {
        clean
    }
}

/// Tooltip for a pinned folder chip: full sanitized path (plus label if custom) and interaction hint.
pub fn chip_tooltip(pin: &PinnedPath) -> String {
    let safe_path = path_text(pin.path.as_bytes());
    if pin.label.trim().is_empty() {
        format!("{safe_path}\nClick to jump \u{b7} Right-click to rename")
    } else {
        format!(
            "{} \u{2014} {safe_path}\nClick to jump \u{b7} Right-click to rename",
            display_label(pin)
        )
    }
}

/// Tooltip for the Pin / Unpin button in standalone and docked toolbars.
pub fn pin_button_tooltip(private: bool, can_pin: bool, pinned: bool) -> &'static str {
    if private {
        "Pinned folders are disabled in Private sessions"
    } else if !can_pin {
        "Connect to a folder to pin it"
    } else if pinned {
        "Unpin this folder"
    } else {
        "Pin this folder"
    }
}

/// Derive `(pin_enabled, is_pinned, is_private)` for `BarState` from the remote view state.
pub fn bar_pin_state(
    private: bool,
    connected: bool,
    has_host_key: bool,
    cwd: &[u8],
    pins: &[PinnedPath],
) -> (bool, bool, bool) {
    if private {
        return (false, false, true);
    }
    let cwd_norm = cwd_string(cwd);
    let pinned = cwd_norm
        .as_deref()
        .is_some_and(|c| is_current_pinned(pins, c).is_some());
    let enabled = connected && has_host_key && cwd_norm.is_some();
    (enabled, pinned, false)
}

/// Render the slim pinned-folder chip strip for both standalone and docked Files views.
#[allow(clippy::too_many_arguments)]
pub fn render_pin_strip(
    pins: &[PinnedPath],
    current_cwd: Option<&str>,
    connected: bool,
    compact: bool,
    p: &Palette,
    on_jump: impl Fn(String, &mut Window, &mut App) + Clone + 'static,
    on_remove: impl Fn(String, &mut Window, &mut App) + Clone + 'static,
    on_rename: impl Fn(PinnedPath, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let hover = p.hover;
    let mut strip = div()
        .id(if compact {
            "files-pins-docked"
        } else {
            "files-pins-strip"
        })
        .flex_none()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(if compact { 3.0 } else { 4.0 }))
        .px(px(if compact { 4.0 } else { 6.0 }))
        .py(px(if compact { 2.0 } else { 3.0 }));
    if compact {
        strip = strip
            .max_h(px(48.0))
            .overflow_hidden()
            .border_b_1()
            .border_color(hsla(p.border));
    }

    for (idx, pin) in pins.iter().enumerate() {
        let active = current_cwd.is_some_and(|c| c == pin.path);
        let label = display_label(pin);
        let tip = chip_tooltip(pin);
        let jump_path = pin.path.clone();
        let remove_id = pin.id.clone();
        let rename_pin = pin.clone();
        let on_jump = on_jump.clone();
        let on_remove = on_remove.clone();
        let on_rename = on_rename.clone();

        let (bg, border, fg) = if active {
            (p.selected, p.accent, p.selected_text)
        } else {
            (p.raised, p.border, p.text)
        };

        let remove_btn = div()
            .id((
                if compact {
                    "files-pin-x-dock"
                } else {
                    "files-pin-x"
                },
                idx,
            ))
            .px(px(2.0))
            .rounded(px(2.0))
            .text_size(px(11.0))
            .text_color(hsla(p.text_dim))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(hover)).text_color(hsla(fg)))
            .child("\u{d7}")
            .tooltip(tooltip("Unpin folder", *p))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_e: &ClickEvent, w, cx| {
                cx.stop_propagation();
                on_remove(remove_id.clone(), w, cx);
            });

        let mut chip = div()
            .id((
                if compact {
                    "files-pin-dock"
                } else {
                    "files-pin"
                },
                idx,
            ))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .h(px(if compact { 18.0 } else { 20.0 }))
            .px(px(if compact { 5.0 } else { 6.0 }))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(border))
            .bg(hsla(bg))
            .text_size(px(if compact { 11.0 } else { 12.0 }))
            .text_color(hsla(if connected { fg } else { p.text_dim }))
            .tooltip(tooltip(tip, *p))
            .child(label)
            .child(remove_btn)
            .on_mouse_down(MouseButton::Right, move |_e: &MouseDownEvent, w, cx| {
                cx.stop_propagation();
                on_rename(rename_pin.clone(), w, cx);
            });

        if connected {
            chip = chip
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(hover)))
                .on_click(move |_e: &ClickEvent, w, cx| {
                    cx.stop_propagation();
                    on_jump(jump_path.clone(), w, cx);
                });
        } else {
            chip = chip.opacity(0.65);
        }

        strip = strip.child(chip);
    }

    strip.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(id: &str, path: &str, label: &str) -> PinnedPath {
        PinnedPath {
            id: id.into(),
            host_key: "host:alice@example.com:22".into(),
            path: path.into(),
            label: label.into(),
            position: 0,
            created_at: 1,
        }
    }

    #[test]
    fn pin_host_key_maps_bookmarks_and_targets_and_blocks_private() {
        assert_eq!(
            pin_host_key_for(&HostKey::Bookmark("bm-42".into())),
            Some("bookmark:bm-42".into())
        );
        assert_eq!(
            pin_host_key_for(&HostKey::Target {
                user: "alice".into(),
                host: "Prod.Example.COM".into(),
                port: 2222,
                private: false,
            }),
            Some("host:alice@prod.example.com:2222".into())
        );
        assert_eq!(
            pin_host_key_for(&HostKey::Target {
                user: "alice".into(),
                host: "prod.example.com".into(),
                port: 22,
                private: true,
            }),
            None,
            "private sessions must never map to a pin host key"
        );
        // Password-like userinfo is refused cleanly.
        assert_eq!(
            pin_host_key_for(&HostKey::Target {
                user: "alice:secret".into(),
                host: "prod.example.com".into(),
                port: 22,
                private: false,
            }),
            None
        );
    }

    #[test]
    fn is_current_pinned_normalizes_slashes() {
        let pins = vec![pin("1", "/var/log", "Logs"), pin("2", "/", "Root")];
        assert_eq!(
            is_current_pinned(&pins, "/var/log/").map(|p| p.id.as_str()),
            Some("1")
        );
        assert_eq!(
            is_current_pinned(&pins, "//var///log//").map(|p| p.id.as_str()),
            Some("1")
        );
        assert_eq!(
            is_current_pinned(&pins, "///").map(|p| p.id.as_str()),
            Some("2")
        );
        assert_eq!(is_current_pinned(&pins, "/etc"), None);
        assert_eq!(is_current_pinned(&pins, "relative/path"), None);
    }

    #[test]
    fn display_label_uses_custom_label_or_basename_and_sanitizes() {
        assert_eq!(display_label(&pin("1", "/var/log", "")), "log");
        assert_eq!(display_label(&pin("2", "/var/log", "App Logs")), "App Logs");
        assert_eq!(display_label(&pin("3", "/", "")), "/");
        assert_eq!(display_label(&pin("4", "/etc/nginx", "  Nginx  ")), "Nginx");
        // Control / bidi characters are stripped safely.
        let hostile = pin("5", "/var/log", "safe\u{202e}name\x1b[31m");
        let shown = display_label(&hostile);
        assert!(!shown.contains('\u{202e}'));
        assert!(!shown.contains('\x1b'));
    }

    #[test]
    fn bar_pin_state_and_tooltips_handle_private_disconnected_and_pinned() {
        let pins = vec![pin("1", "/var/log", "")];

        // Private session: always disabled, never reports pinned.
        assert_eq!(
            bar_pin_state(true, true, false, b"/var/log", &pins),
            (false, false, true)
        );
        assert_eq!(
            pin_button_tooltip(true, false, false),
            "Pinned folders are disabled in Private sessions"
        );

        // Disconnected: disabled, but still knows if cwd is pinned.
        assert_eq!(
            bar_pin_state(false, false, true, b"/var/log", &pins),
            (false, true, false)
        );
        assert_eq!(
            pin_button_tooltip(false, false, true),
            "Connect to a folder to pin it"
        );

        // Connected & pinned
        assert_eq!(
            bar_pin_state(false, true, true, b"/var/log/", &pins),
            (true, true, false)
        );
        assert_eq!(pin_button_tooltip(false, true, true), "Unpin this folder");

        // Connected & unpinned
        assert_eq!(
            bar_pin_state(false, true, true, b"/etc", &pins),
            (true, false, false)
        );
        assert_eq!(pin_button_tooltip(false, true, false), "Pin this folder");

        // Non-UTF-8 cwd cannot be pinned
        assert_eq!(
            bar_pin_state(false, true, true, b"/var/\xffbad", &pins),
            (false, false, false)
        );
    }
}
