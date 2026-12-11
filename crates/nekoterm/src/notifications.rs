//! Terminal notification policy (`ui.notifications`), per-pane rate limiting, and toast
//! formatting.

use nekoterm_core::shell_integration::TermNotification;
use nekoterm_store::settings::AppSettings;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Generic settings key for terminal notifications (`OSC 9`, `OSC 777`, `OSC 99`).
pub const KEY: &str = "ui.notifications";

/// Minimum time between accepted notifications per pane.
pub const RATE_LIMIT: Duration = Duration::from_secs(2);

/// Maximum queued notifications waiting for the UI wake-up per pane.
pub const MAX_QUEUED: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NotifyMode {
    Off,
    #[default]
    Background,
    Always,
}

pub fn serialize(m: NotifyMode) -> &'static str {
    match m {
        NotifyMode::Off => "off",
        NotifyMode::Background => "background",
        NotifyMode::Always => "always",
    }
}

pub fn parse(s: &str) -> NotifyMode {
    match s {
        "off" => NotifyMode::Off,
        "always" => NotifyMode::Always,
        _ => NotifyMode::Background,
    }
}

pub fn chosen(s: &AppSettings) -> NotifyMode {
    s.extra
        .get(KEY)
        .and_then(|v| v.as_str())
        .map_or(NotifyMode::Background, parse)
}

/// Whether a notification from a pane should be shown as a toast.
/// `pane_focused_and_active` is true when the pane is the active pane of the active tab (and
/// visible, not hidden by zoom).
pub fn should_notify(mode: NotifyMode, pane_focused_and_active: bool, window_active: bool) -> bool {
    match mode {
        NotifyMode::Off => false,
        NotifyMode::Always => true,
        NotifyMode::Background => !(pane_focused_and_active && window_active),
    }
}

/// Format a notification toast naming the source tab plus sanitized title/body, capped safely
/// for display.
pub fn format_toast(tab_label: &str, title: &str, body: &str) -> String {
    let raw = match (title.is_empty(), body.is_empty()) {
        (false, false) => format!("{tab_label}: {title} \u{2014} {body}"),
        (false, true) => format!("{tab_label}: {title}"),
        (true, false) => format!("{tab_label}: {body}"),
        (true, true) => tab_label.to_string(),
    };
    crate::ui::display::message_text(&raw)
}

/// The toast for a trigger rule's Notify flag: the same rule as a terminal notification (the
/// Notifications setting and whether the pane is being looked at), naming the tab it came from.
/// `more` alerts of the pane's rules held back by the rate limit since the last one shown are
/// counted after the rule's name, outside its quotes. `None` when it must stay quiet.
pub fn trigger_toast(
    mode: NotifyMode,
    pane_focused_and_active: bool,
    window_active: bool,
    tab_label: &str,
    rule_name: &str,
    more: usize,
) -> Option<String> {
    should_notify(mode, pane_focused_and_active, window_active).then(|| {
        crate::ui::display::message_text(&with_more_of(
            format!("{tab_label}: trigger \"{rule_name}\" matched"),
            more,
            "more alerts",
        ))
    })
}

/// `text` with "(+N more)" when `more` notices were held back by a rate limit since the last
/// one shown (nothing added for 0).
pub fn with_more(text: String, more: usize) -> String {
    with_more_of(text, more, "more")
}

/// [`with_more`] saying what was held back: "(+N more alerts)". The count is shared by every
/// rule of a pane, so it names alerts, not the rule that is shown.
pub fn with_more_of(text: String, more: usize, what: &str) -> String {
    match (more, text.is_empty()) {
        (0, _) => text,
        (n, true) => format!("+{n} {what}"),
        (n, false) => format!("{text} (+{n} {what})"),
    }
}

/// Per-pane bounded, rate-limited notification queue.
#[derive(Default)]
pub struct NotificationQueue {
    items: VecDeque<TermNotification>,
    last_accepted: Option<Instant>,
    /// Notifications refused by the rate limit since the last accepted one: the next accepted one
    /// says so ("+N more"). A flood that ends with no later notification leaves no trace: nothing
    /// is accepted to carry the count.
    suppressed: usize,
}

impl std::fmt::Debug for NotificationQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationQueue")
            .field("queued", &self.items.len())
            .finish()
    }
}

impl NotificationQueue {
    /// Enqueue a notification if [`RATE_LIMIT`] has elapsed since the previous accepted one.
    /// Returns `true` if queued, `false` if rate-limited or empty.
    pub fn push_at(&mut self, now: Instant, title: String, body: String) -> bool {
        if title.is_empty() && body.is_empty() {
            return false;
        }
        if let Some(prev) = self.last_accepted
            && now.saturating_duration_since(prev) < RATE_LIMIT
        {
            self.suppressed += 1;
            return false;
        }
        self.last_accepted = Some(now);
        if self.items.len() >= MAX_QUEUED {
            self.items.pop_front();
        }
        let body = with_more(body, std::mem::take(&mut self.suppressed));
        self.items.push_back(TermNotification { title, body });
        true
    }

    pub fn take_all(&mut self) -> Vec<TermNotification> {
        self.items.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn setting_defaults_to_background_and_parses_all_modes() {
        let mut s = AppSettings::default();
        assert_eq!(chosen(&s), NotifyMode::Background);
        s.extra.insert(KEY.into(), json!("off"));
        assert_eq!(chosen(&s), NotifyMode::Off);
        s.extra.insert(KEY.into(), json!("always"));
        assert_eq!(chosen(&s), NotifyMode::Always);
        s.extra.insert(KEY.into(), json!("background"));
        assert_eq!(chosen(&s), NotifyMode::Background);
    }

    #[test]
    fn trigger_toast_follows_the_notifications_setting_and_names_the_tab() {
        assert_eq!(
            trigger_toast(NotifyMode::Off, false, false, "build", "Errors", 0),
            None
        );
        assert_eq!(
            trigger_toast(NotifyMode::Background, true, true, "build", "Errors", 0),
            None
        );
        let t = trigger_toast(NotifyMode::Background, false, true, "build", "Errors", 0).unwrap();
        assert!(t.contains("build") && t.contains("Errors"), "{t}");
        let t = trigger_toast(NotifyMode::Always, true, true, "build", "Errors", 0).unwrap();
        assert!(t.contains("build") && t.contains("Errors"), "{t}");
    }

    #[test]
    fn a_held_back_count_follows_the_quoted_rule_name() {
        let t = trigger_toast(NotifyMode::Always, false, false, "build", "Errors", 2).unwrap();
        assert_eq!(t, "build: trigger \"Errors\" matched (+2 more alerts)");
        let t = trigger_toast(NotifyMode::Always, false, false, "build", "Errors", 0).unwrap();
        assert_eq!(t, "build: trigger \"Errors\" matched");
    }

    #[test]
    fn should_notify_respects_modes_and_focus() {
        assert!(!should_notify(NotifyMode::Off, false, false));
        assert!(!should_notify(NotifyMode::Off, true, true));

        // Background notifies when tab/pane is unfocused OR window is inactive.
        assert!(!should_notify(NotifyMode::Background, true, true));
        assert!(should_notify(NotifyMode::Background, false, true));
        assert!(should_notify(NotifyMode::Background, true, false));
        assert!(should_notify(NotifyMode::Background, false, false));

        // Always notifies regardless of focus or window state.
        assert!(should_notify(NotifyMode::Always, true, true));
        assert!(should_notify(NotifyMode::Always, false, false));
    }

    #[test]
    fn rate_limit_drops_notifications_within_two_seconds() {
        let mut q = NotificationQueue::default();
        let t0 = Instant::now();
        assert!(q.push_at(t0, "Build".into(), "First".into()));
        assert!(!q.push_at(
            t0 + Duration::from_millis(500),
            "Build".into(),
            "Flood".into()
        ));
        assert!(!q.push_at(
            t0 + Duration::from_millis(1999),
            "Build".into(),
            "Flood2".into()
        ));
        assert!(q.push_at(t0 + RATE_LIMIT, "Build".into(), "Second".into()));

        let drained = q.take_all();
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].body, "First");
        assert_eq!(
            drained[1].body, "Second (+2 more)",
            "the two refused ones leave a trace on the next one"
        );
        assert!(q.take_all().is_empty());
    }

    #[test]
    fn with_more_names_what_the_rate_limit_held_back() {
        assert_eq!(with_more("Done".into(), 0), "Done");
        assert_eq!(with_more("Done".into(), 3), "Done (+3 more)");
        assert_eq!(with_more(String::new(), 1), "+1 more");
        assert_eq!(
            with_more_of("Rule".into(), 2, "more alerts"),
            "Rule (+2 more alerts)"
        );
    }

    #[test]
    fn toast_formatting_includes_tab_and_sanitizes() {
        assert_eq!(
            format_toast("prod-web", "Deploy", "OK"),
            "prod-web: Deploy \u{2014} OK"
        );
        assert_eq!(format_toast("bash", "", "Build done"), "bash: Build done");
        assert_eq!(format_toast("bash", "Alert", ""), "bash: Alert");
    }
}
