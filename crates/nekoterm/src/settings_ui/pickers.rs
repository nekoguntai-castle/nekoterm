//! Settings rows that pick a value instead of taking typed text: the default shell (the shells
//! found on this computer, or a program chosen with Browse), the AWS profile (the ones in the
//! AWS settings files) and the AWS region. The choices and what a choice stores are decided by the
//! pure functions here; the dialog code only draws them.

use super::SettingsDialog;
use crate::shell_picker::shell_label;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::Palette;
use crate::ui::select::SelectOption;
use crate::ui::widgets::{Btn, message};
use gpui::{Context, Div, ParentElement, Styled, div, px};
use nekoterm_core::shell::ShellProfile;
use std::path::PathBuf;

/// The select value of "use the system default".
pub const DEFAULT_VALUE: &str = "";
const SHELL_PREFIX: &str = "shell:";
const OTHER_PREFIX: &str = "other:";

/// What the shell drop-down lists, and which entry is selected for the stored shell
/// (`exec`, `args`). A stored program that is none of the found shells is listed as "Other".
pub fn shell_options(
    profiles: &[ShellProfile],
    exec: Option<&str>,
    args: &[String],
    default_exec: &str,
) -> (Vec<SelectOption>, String) {
    let default_name = crate::tab_label::shell_short_name(default_exec);
    let mut options = vec![SelectOption::new(
        DEFAULT_VALUE,
        format!("System default ({default_name})"),
    )];
    let mut seen: Vec<&str> = Vec::new();
    for p in profiles {
        if p.exec.trim().is_empty() || seen.contains(&p.id.as_str()) {
            continue;
        }
        seen.push(&p.id);
        options.push(SelectOption::new(
            format!("{SHELL_PREFIX}{}", p.id),
            shell_label(p),
        ));
    }
    let exec = exec.map(str::trim).filter(|e| !e.is_empty());
    let selected = match exec {
        None => DEFAULT_VALUE.to_string(),
        Some(e) => {
            let same = |a: &str, b: &str| {
                if cfg!(windows) {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            };
            let exact = profiles
                .iter()
                .find(|p| same(&p.exec, e) && p.args == args && !p.exec.trim().is_empty());
            let plain = profiles
                .iter()
                .find(|p| same(&p.exec, e) && p.args.is_empty());
            match exact.or(plain) {
                Some(p) => format!("{SHELL_PREFIX}{}", p.id),
                None => {
                    let value = format!("{OTHER_PREFIX}{e}");
                    options.push(SelectOption::new(
                        value.clone(),
                        format!("Other: {}", display_text(e, 60)),
                    ));
                    value
                }
            }
        }
    };
    (options, selected)
}

/// What choosing `value` in the shell drop-down stores: the program (`None` clears it) and the
/// arguments that go with that shell. `None` when the value names nothing (an "Other" entry is
/// only a label for what is stored already).
pub fn shell_choice(
    value: &str,
    profiles: &[ShellProfile],
) -> Option<(Option<String>, Vec<String>)> {
    if value == DEFAULT_VALUE {
        return Some((None, Vec::new()));
    }
    let id = value.strip_prefix(SHELL_PREFIX)?;
    let p = profiles.iter().find(|p| p.id == id)?;
    Some((Some(p.exec.clone()), p.args.clone()))
}

/// The profile names an AWS config file and a credentials file define, "default" first, then
/// alphabetical. Names the AWS tools in Settings would refuse are left out.
pub fn aws_profile_names(config: &str, credentials: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut add = |n: &str| {
        let n = n.trim();
        if nekoterm_core::host_discovery::validate_aws_cli_value(n) && !names.iter().any(|x| x == n)
        {
            names.push(n.to_string());
        }
    };
    for line in config.lines() {
        let l = line.trim();
        let Some(inner) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) else {
            continue;
        };
        let inner = inner.trim();
        if inner == "default" {
            add("default");
        } else if let Some(n) = inner.strip_prefix("profile ") {
            add(n);
        }
    }
    for line in credentials.lines() {
        let l = line.trim();
        if let Some(inner) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            add(inner);
        }
    }
    names.sort_by_key(|n| (n != "default", n.to_lowercase()));
    names
}

/// The profile drop-down: "AWS default" (nothing stored), the profiles found, and the stored
/// profile when it is not among them (so a value set earlier stays visible).
pub fn aws_profile_options(found: &[String], current: &str) -> (Vec<SelectOption>, String) {
    let mut options = vec![SelectOption::new("", "AWS default")];
    options.extend(
        found
            .iter()
            .map(|n| SelectOption::new(n.clone(), n.clone())),
    );
    let cur = current.trim();
    if !cur.is_empty() && !found.iter().any(|n| n == cur) {
        options.push(SelectOption::new(
            cur,
            format!("{} (not in your AWS settings)", display_text(cur, 60)),
        ));
    }
    (options, cur.to_string())
}

/// The regions offered: code and place.
pub const AWS_REGIONS: &[(&str, &str)] = &[
    ("us-east-1", "N. Virginia"),
    ("us-east-2", "Ohio"),
    ("us-west-1", "N. California"),
    ("us-west-2", "Oregon"),
    ("ca-central-1", "Canada"),
    ("sa-east-1", "Sao Paulo"),
    ("eu-west-1", "Ireland"),
    ("eu-west-2", "London"),
    ("eu-west-3", "Paris"),
    ("eu-central-1", "Frankfurt"),
    ("eu-central-2", "Zurich"),
    ("eu-north-1", "Stockholm"),
    ("eu-south-1", "Milan"),
    ("me-south-1", "Bahrain"),
    ("me-central-1", "UAE"),
    ("af-south-1", "Cape Town"),
    ("ap-south-1", "Mumbai"),
    ("ap-northeast-1", "Tokyo"),
    ("ap-northeast-2", "Seoul"),
    ("ap-northeast-3", "Osaka"),
    ("ap-southeast-1", "Singapore"),
    ("ap-southeast-2", "Sydney"),
    ("ap-southeast-3", "Jakarta"),
    ("ap-east-1", "Hong Kong"),
];

/// The region drop-down: "AWS default", the regions above, and the stored region when it is not
/// one of them.
pub fn aws_region_options(current: &str) -> (Vec<SelectOption>, String) {
    let mut options = vec![SelectOption::new("", "AWS default")];
    options.extend(
        AWS_REGIONS
            .iter()
            .map(|(code, place)| SelectOption::new(*code, format!("{code} ({place})"))),
    );
    let cur = current.trim();
    if !cur.is_empty() && !AWS_REGIONS.iter().any(|(c, _)| *c == cur) {
        options.push(SelectOption::new(cur, display_text(cur, 60)));
    }
    (options, cur.to_string())
}

/// Read the AWS config and credentials files (off the UI thread; a missing file is empty text).
pub fn read_aws_profiles() -> Vec<String> {
    fn read(var: &str, file: &str) -> String {
        let path = std::env::var_os(var)
            .map(PathBuf::from)
            .or_else(|| nekoterm_core::platform::home_dir().map(|h| h.join(".aws").join(file)));
        let Some(path) = path else {
            return String::new();
        };
        // The files are small; a huge one is not an AWS settings file.
        match std::fs::metadata(&path) {
            Ok(m) if m.len() <= 1 << 20 => std::fs::read_to_string(path).unwrap_or_default(),
            _ => String::new(),
        }
    }
    aws_profile_names(
        &read("AWS_CONFIG_FILE", "config"),
        &read("AWS_SHARED_CREDENTIALS_FILE", "credentials"),
    )
}

impl SettingsDialog {
    /// Make the shell drop-down show what is stored (and what was found).
    pub(super) fn refresh_shell_select(&mut self, cx: &mut Context<Self>) {
        let (options, selected) = shell_options(
            &self.shells,
            self.s.default_shell.as_deref(),
            &self.s.default_shell_args,
            &nekoterm_core::shell::default_profile().exec,
        );
        self.shell_err = self
            .s
            .default_shell
            .as_deref()
            .and_then(super::shell_problem);
        self.shell_select.update(cx, |sel, cx| {
            sel.set_options(options, cx);
            sel.set_selected(Some(&selected), cx);
        });
        cx.notify();
    }

    pub(super) fn apply_shell_choice(&mut self, value: &str, cx: &mut Context<Self>) {
        let Some((exec, args)) = shell_choice(value, &self.shells) else {
            return;
        };
        self.queue(
            "default_shell",
            {
                let exec = exec.clone();
                move |s| s.default_shell = exec.clone()
            },
            cx,
        );
        self.queue(
            "default_shell_args",
            move |s| s.default_shell_args = args.clone(),
            cx,
        );
        self.flush(cx);
        self.refresh_shell_select(cx);
    }

    fn browse_shell(&mut self, cx: &mut Context<Self>) {
        crate::path_pick::browse_path(
            cx,
            true,
            false,
            "Choose a shell program",
            |this: &mut Self, path, cx| {
                let exec = path.to_string_lossy().to_string();
                this.queue(
                    "default_shell",
                    move |s| s.default_shell = Some(exec.clone()),
                    cx,
                );
                this.flush(cx);
                this.refresh_shell_select(cx);
            },
            |this: &mut Self, why, cx| {
                this.shell_err = Some(why);
                cx.notify();
            },
        );
    }

    pub(super) fn shell_control(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let mut col = div().vbox().gap(px(2.0)).child(
            div()
                .hbox_center()
                .gap(px(8.0))
                .child(self.shell_select.clone())
                .child(
                    Btn::secondary("shell-browse", "Browse...", p)
                        .on(cx.listener(|this, _e, _w, cx| this.browse_shell(cx))),
                ),
        );
        if let Some(e) = &self.shell_err {
            col = col.child(message(e.clone(), p.danger));
        }
        col
    }

    pub(super) fn apply_aws_choice(
        &mut self,
        is_profile: bool,
        value: String,
        cx: &mut Context<Self>,
    ) {
        let key = if is_profile {
            crate::host_discovery_ui::KEY_AWS_PROFILE
        } else {
            crate::host_discovery_ui::KEY_AWS_REGION
        };
        self.queue(
            key,
            move |s| crate::host_discovery_ui::set_aws_text_key(s, key, &value),
            cx,
        );
        self.flush(cx);
    }

    /// Make the two AWS drop-downs show what is stored (and what was found).
    pub(super) fn refresh_aws_selects(&mut self, cx: &mut Context<Self>) {
        let (po, ps) = aws_profile_options(
            &self.aws_profiles,
            &crate::host_discovery_ui::aws_profile(&self.s),
        );
        self.aws_profile_select.update(cx, |sel, cx| {
            sel.set_options(po, cx);
            sel.set_selected(Some(&ps), cx);
        });
        let (ro, rs) = aws_region_options(&crate::host_discovery_ui::aws_region(&self.s));
        self.aws_region_select.update(cx, |sel, cx| {
            sel.set_options(ro, cx);
            sel.set_selected(Some(&rs), cx);
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::shell::ShellKind;

    fn prof(id: &str, name: &str, exec: &str, args: &[&str], kind: ShellKind) -> ShellProfile {
        ShellProfile {
            id: id.into(),
            name: name.into(),
            exec: exec.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            kind,
        }
    }

    fn shells() -> Vec<ShellProfile> {
        vec![
            prof(
                "pwsh",
                "PowerShell",
                "C:\\Tools\\pwsh.exe",
                &[],
                ShellKind::PowerShell,
            ),
            prof(
                "cmd",
                "Command Prompt",
                "C:\\Windows\\cmd.exe",
                &[],
                ShellKind::Cmd,
            ),
            prof(
                "wsl:Ubuntu",
                "Ubuntu (WSL)",
                "wsl.exe",
                &["-d", "Ubuntu"],
                ShellKind::Wsl,
            ),
            prof(
                "wsl:Debian",
                "Debian (WSL)",
                "wsl.exe",
                &["-d", "Debian"],
                ShellKind::Wsl,
            ),
        ]
    }

    fn values(o: &[SelectOption]) -> Vec<&str> {
        o.iter().map(|o| o.value.as_str()).collect()
    }

    #[test]
    fn nothing_stored_selects_the_system_default_first() {
        let (o, sel) = shell_options(&shells(), None, &[], "C:\\Tools\\pwsh.exe");
        assert_eq!(sel, DEFAULT_VALUE);
        assert_eq!(o[0].value, "");
        assert!(o[0].label.starts_with("System default"), "{}", o[0].label);
        assert_eq!(o.len(), 5);
    }

    #[test]
    fn a_found_shell_is_selected_by_program_and_arguments() {
        let args = vec!["-d".to_string(), "Debian".to_string()];
        let (_, sel) = shell_options(&shells(), Some("wsl.exe"), &args, "x");
        assert_eq!(sel, "shell:wsl:Debian");
        let (_, sel) = shell_options(&shells(), Some("C:\\Windows\\cmd.exe"), &[], "x");
        assert_eq!(sel, "shell:cmd");
    }

    #[test]
    fn a_found_shell_with_extra_arguments_is_still_that_shell() {
        let args = vec!["-NoLogo".to_string()];
        let (o, sel) = shell_options(&shells(), Some("C:\\Tools\\pwsh.exe"), &args, "x");
        assert_eq!(sel, "shell:pwsh");
        assert!(!values(&o).iter().any(|v| v.starts_with("other:")));
    }

    #[test]
    fn an_unknown_program_is_listed_as_other_and_stays_visible() {
        let (o, sel) = shell_options(&shells(), Some("/opt/fish/bin/fish"), &[], "x");
        assert_eq!(sel, "other:/opt/fish/bin/fish");
        assert_eq!(o.last().unwrap().label, "Other: /opt/fish/bin/fish");
    }

    #[test]
    fn choosing_a_shell_stores_its_program_and_arguments() {
        assert_eq!(
            shell_choice("shell:wsl:Ubuntu", &shells()),
            Some((Some("wsl.exe".into()), vec!["-d".into(), "Ubuntu".into()]))
        );
        assert_eq!(shell_choice("", &shells()), Some((None, Vec::new())));
        // The "Other" entry only labels what is stored; picking it again changes nothing.
        assert_eq!(shell_choice("other:/opt/fish", &shells()), None);
        assert_eq!(shell_choice("shell:gone", &shells()), None);
    }

    #[test]
    fn aws_profiles_come_from_both_files_default_first() {
        let config = "[default]\nregion = us-east-1\n\n[profile work]\nsso_session = s\n\n[sso-session s]\nx = y\n\n[profile  spaced out]\n[profile -bad]\n[services s3]\n";
        let creds = "[default]\naws_access_key_id = X\n[ci]\n[work]\n";
        assert_eq!(
            aws_profile_names(config, creds),
            vec!["default", "ci", "work"]
        );
        assert!(aws_profile_names("", "").is_empty());
    }

    #[test]
    fn a_stored_aws_profile_that_was_not_found_is_kept_in_the_list() {
        let found = vec!["default".to_string(), "work".to_string()];
        let (o, sel) = aws_profile_options(&found, "legacy");
        assert_eq!(sel, "legacy");
        assert_eq!(values(&o), vec!["", "default", "work", "legacy"]);
        let (o, sel) = aws_profile_options(&found, "work");
        assert_eq!((sel.as_str(), o.len()), ("work", 3));
        let (_, sel) = aws_profile_options(&found, "");
        assert_eq!(sel, "");
    }

    #[test]
    fn a_stored_region_that_is_not_listed_is_kept_in_the_list() {
        let (o, sel) = aws_region_options("us-gov-west-1");
        assert_eq!(sel, "us-gov-west-1");
        assert_eq!(o.last().unwrap().value, "us-gov-west-1");
        let (o, sel) = aws_region_options("eu-west-1");
        assert_eq!(sel, "eu-west-1");
        assert_eq!(o.len(), AWS_REGIONS.len() + 1);
        // Every listed region is a value the AWS commands accept.
        assert!(
            AWS_REGIONS
                .iter()
                .all(|(c, _)| nekoterm_core::host_discovery::validate_aws_cli_value(c))
        );
    }
}
