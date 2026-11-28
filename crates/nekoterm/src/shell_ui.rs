//! Shell integration in the app: the setting, the titles built from the working directory, and the
//! dialog that shows the opt-in shell snippets. What the terminal learns from the shell is in
//! `shell_state.rs` and `nekoterm_core::shell_integration`; nothing here touches a shell.

use crate::app::AppRequest;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{ButtonKind, button, segment, segmented};
use gpui::{
    ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Window, div, px,
};
use nekoterm_core::shell_integration::WorkingDir;
use nekoterm_store::settings::AppSettings;

/// The window's title when no directory is known.
pub const WINDOW_TITLE: &str = "NekoTerm";

/// Longest directory text in the window title (the title is chrome, the text came from a program).
const TITLE_DIR_MAX: usize = 120;

/// Stored under the generic `ui.*` settings keys: absent means on.
pub const NEW_IN_CWD_KEY: &str = "ui.shell_new_in_cwd";

/// Do a new tab and a split start the shell in the active pane's working directory?
pub fn new_in_cwd(s: &AppSettings) -> bool {
    s.extra
        .get(NEW_IN_CWD_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// The window title for the active pane's directory: "NekoTerm — <directory>", with a local
/// home shortened to `~` and a remote path as host:path. Without a directory, "NekoTerm".
pub fn window_title(dir: Option<&(WorkingDir, bool)>, home: Option<&str>) -> String {
    let Some((w, local)) = dir else {
        return WINDOW_TITLE.to_string();
    };
    let shown = crate::ui::display::display_text(&w.display(home, *local), TITLE_DIR_MAX);
    if shown.is_empty() {
        WINDOW_TITLE.to_string()
    } else {
        format!("{WINDOW_TITLE} \u{2014} {shown}")
    }
}

/// The tab strip label: the title the shell set, or the directory's last name while the title is
/// still the tab's default (`is_default`: nothing set it).
pub fn tab_label(
    title: &str,
    is_default: bool,
    dir: Option<&(WorkingDir, bool)>,
    home: Option<&str>,
) -> String {
    match dir {
        Some((w, local)) if is_default => {
            let leaf = crate::ui::display::display_text(&w.leaf(home, *local), 40);
            if leaf.is_empty() {
                title.to_string()
            } else {
                leaf
            }
        }
        _ => title.to_string(),
    }
}

/// The home directory as text, for shortening paths.
pub fn home_text() -> Option<String> {
    nekoterm_core::platform::home_dir().and_then(|h| h.to_str().map(str::to_string))
}

// ------------------------------------------------------------------ the snippets

pub const BASH: &str = include_str!("../../../assets/shell-integration/nekoterm.bash");
pub const ZSH: &str = include_str!("../../../assets/shell-integration/nekoterm.zsh");
pub const FISH: &str = include_str!("../../../assets/shell-integration/nekoterm.fish");
pub const POWERSHELL: &str = include_str!("../../../assets/shell-integration/nekoterm.ps1");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

impl ShellKind {
    pub const ALL: [ShellKind; 4] = [
        ShellKind::Bash,
        ShellKind::Zsh,
        ShellKind::Fish,
        ShellKind::PowerShell,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Zsh => "zsh",
            ShellKind::Fish => "fish",
            ShellKind::PowerShell => "PowerShell",
        }
    }

    pub fn snippet(self) -> &'static str {
        match self {
            ShellKind::Bash => BASH,
            ShellKind::Zsh => ZSH,
            ShellKind::Fish => FISH,
            ShellKind::PowerShell => POWERSHELL,
        }
    }

    /// Where it goes.
    pub fn target(self) -> &'static str {
        match self {
            ShellKind::Bash => "the end of ~/.bashrc",
            ShellKind::Zsh => "the end of ~/.zshrc, after the prompt theme",
            ShellKind::Fish => "~/.config/fish/config.fish",
            ShellKind::PowerShell => "the end of $PROFILE (notepad $PROFILE)",
        }
    }

    /// Extra setup text for shells that need it.
    pub fn note(self) -> Option<&'static str> {
        match self {
            ShellKind::PowerShell => Some(
                "If $PROFILE does not exist yet, create it first: New-Item -Force $PROFILE. \
                 Windows PowerShell 5.1 blocks profile scripts by default; to allow your own \
                 scripts run: Set-ExecutionPolicy -Scope CurrentUser RemoteSigned",
            ),
            _ => None,
        }
    }

    /// The shell named by a `$SHELL`-style path.
    pub fn of_path(p: &str) -> Option<ShellKind> {
        let name = p.rsplit(['/', '\\']).next().unwrap_or(p);
        let name = name.trim_end_matches(".exe");
        if name.eq_ignore_ascii_case("pwsh") || name.eq_ignore_ascii_case("powershell") {
            return Some(ShellKind::PowerShell);
        }
        ShellKind::ALL.into_iter().find(|k| name == k.label())
    }
}

/// The dialog "Show shell integration setup": the lines to add for one shell, and a Copy button.
pub struct ShellSetupDialog {
    shell: ShellKind,
    focus: FocusHandle,
    scroll: ScrollHandle,
    copied: bool,
}

impl EventEmitter<AppRequest> for ShellSetupDialog {}

impl Focusable for ShellSetupDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ShellSetupDialog {
    pub fn new(cx: &mut Context<Self>) -> ShellSetupDialog {
        let shell = nekoterm_core::default_shell();
        ShellSetupDialog {
            shell: ShellKind::of_path(&shell).unwrap_or(ShellKind::Bash),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            copied: false,
        }
    }

    fn pick(&mut self, k: ShellKind, cx: &mut Context<Self>) {
        self.shell = k;
        self.copied = false;
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.shell.snippet().to_string()));
        self.copied = true;
        cx.notify();
    }
}

impl Render for ShellSetupDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let segs = ShellKind::ALL
            .into_iter()
            .map(|k| {
                segment(
                    gpui::SharedString::from(format!("shell-setup-{}", k.label())),
                    k.label(),
                    k == self.shell,
                    &p,
                    cx.listener(move |this, _e, _w, cx| this.pick(k, cx)),
                )
            })
            .collect();
        let mut text = scroll_container("shell-setup-text", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .max_h(px(320.0))
            .flex()
            .flex_col()
            .p(px(8.0))
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(4.0))
            .bg(hsla(p.input_bg))
            .text_size(px(12.0))
            .text_color(hsla(p.text));
        for line in self.shell.snippet().lines() {
            text = text.child(
                div()
                    .min_h(px(15.0))
                    .whitespace_nowrap()
                    .child(line.to_string()),
            );
        }
        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(div().child(
                "Shell integration is off until you add these lines to your shell. NekoTerm never \
                 changes your shell's files.",
            ))
            .child(segmented("shell-setup-pick", &p, segs))
            .child(
                div()
                    .text_color(hsla(p.text_dim))
                    .child(format!("Add this to {}:", self.shell.target())),
            )
            .child(text)
            .children(
                self.shell
                    .note()
                    .map(|n| div().text_color(hsla(p.text_dim)).child(n)),
            )
            .child(div().text_color(hsla(p.text_dim)).child(
                "It sends the working directory (OSC 7) and prompt marks (OSC 133). Over SSH, \
                 add it on the remote machine too.",
            ))
            .into_any_element();
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "shell-setup-close",
                "Close",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ))
            .child(button(
                "shell-setup-copy",
                if self.copied { "Copied" } else { "Copy" },
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| this.copy(cx)),
            ))
            .into_any_element();
        div()
            .id("shell-setup-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, w, cx| {
                if dialog_key(ev, w, cx) == Some(ModalKey::Cancel) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                "Shell integration setup",
                640.0,
                body,
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote() -> (WorkingDir, bool) {
        (
            WorkingDir {
                host: Some("web".into()),
                path: "/srv/app".into(),
                altered: false,
            },
            true,
        )
    }

    #[test]
    fn the_window_title_shows_the_directory() {
        let home = Some("/home/u");
        assert_eq!(window_title(None, home), "NekoTerm");
        let d = (WorkingDir::local("/home/u/src"), true);
        assert_eq!(window_title(Some(&d), home), "NekoTerm \u{2014} ~/src");
        let d = (WorkingDir::local("/etc"), true);
        assert_eq!(window_title(Some(&d), home), "NekoTerm \u{2014} /etc");
        assert_eq!(
            window_title(Some(&remote()), home),
            "NekoTerm \u{2014} web:/srv/app"
        );
        // An ssh tab: its path is never shortened with the local home.
        let d = (WorkingDir::local("/home/u/x"), false);
        assert_eq!(window_title(Some(&d), home), "NekoTerm \u{2014} /home/u/x");
    }

    #[test]
    fn the_window_title_is_bounded_and_clean() {
        let long = (WorkingDir::local(format!("/{}", "a".repeat(5000))), true);
        let t = window_title(Some(&long), None);
        assert!(t.chars().count() <= WINDOW_TITLE.len() + 3 + TITLE_DIR_MAX);
        let weird = (WorkingDir::local("/a\u{200b}b  c"), true);
        assert_eq!(window_title(Some(&weird), None), "NekoTerm \u{2014} /ab c");
    }

    #[test]
    fn a_tab_keeps_the_title_a_program_set_and_renames_only_the_default() {
        let d = (WorkingDir::local("/home/u/src"), true);
        let home = Some("/home/u");
        assert_eq!(tab_label("bash", true, Some(&d), home), "src");
        assert_eq!(tab_label("vim notes", false, Some(&d), home), "vim notes");
        assert_eq!(tab_label("bash", true, None, home), "bash");
        let h = (WorkingDir::local("/home/u"), true);
        assert_eq!(tab_label("bash", true, Some(&h), home), "~");
    }

    #[test]
    fn the_setting_is_on_unless_turned_off() {
        let mut s = AppSettings::default();
        assert!(new_in_cwd(&s));
        s.extra.insert(NEW_IN_CWD_KEY.into(), false.into());
        assert!(!new_in_cwd(&s));
        s.extra.insert(NEW_IN_CWD_KEY.into(), "x".into());
        assert!(new_in_cwd(&s), "an unreadable value means the default");
    }

    #[test]
    fn the_shell_of_a_path() {
        assert_eq!(ShellKind::of_path("/usr/bin/zsh"), Some(ShellKind::Zsh));
        assert_eq!(ShellKind::of_path("C:\\x\\bash.exe"), Some(ShellKind::Bash));
        assert_eq!(ShellKind::of_path("/bin/sh"), None);
        assert_eq!(
            ShellKind::of_path("C:\\Program Files\\PowerShell\\7\\pwsh.exe"),
            Some(ShellKind::PowerShell)
        );
    }

    #[test]
    fn every_snippet_is_there_and_sends_the_marks() {
        for k in ShellKind::ALL {
            let s = k.snippet();
            assert!(
                s.contains("133;A") && s.contains("133;C") && s.contains("133;D"),
                "{k:?}"
            );
            assert!(s.contains("]7;file://"), "{k:?}");
        }
    }
}
