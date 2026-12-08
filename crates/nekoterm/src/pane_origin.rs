//! Where a local pane came from, and what each way of remembering a pane makes of it.
//!
//! A local PTY pane can be the default shell, a shell picked from the shell list, a local
//! bookmark, a container shell (`docker exec`, `kubectl exec`) or a discovered host
//! (WSL, an SSM session, Multipass, Lima). Only the bookmark has an address that can be
//! reopened by id. The rest must never come back as a plain default shell in the client's
//! directory: that would look like the pane they were, and it is not.
//!
//! [`origin_record`] is the one decision. Session restore, the update restart file and saved
//! layouts all read it, so they cannot disagree about what a pane was. The functions here are
//! pure; `root/layouts.rs` and `root.rs` only move their results into the structures they own.

use serde::{Deserialize, Serialize};

/// What opened a local pane. The bookmark a pane came from is not here: `PaneState` already
/// holds it (`bookmark_id`), and a second copy could disagree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LocalOrigin {
    /// The default shell, or a command-line / deep-link shell. Starts fresh anywhere.
    #[default]
    DefaultShell,
    /// A shell picked from the shell list; `name` is the list's name for it.
    ShellProfile { name: String },
    /// A container shell; `target` is the title the attach command gave it (`docker: web`).
    Container { target: String },
    /// A discovered host; `target` is the title its connect command gave it (`wsl: Ubuntu`).
    Discovered { target: String },
}

/// The kind of target a restored placeholder names (the origins that cannot be reopened from a
/// file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    ShellProfile,
    Container,
    Discovered,
}

impl TargetKind {
    /// What the placeholder says the pane was.
    pub fn noun(self) -> &'static str {
        match self {
            TargetKind::ShellProfile => "A shell from the shell list",
            TargetKind::Container => "A container shell",
            TargetKind::Discovered => "A discovered host",
        }
    }

    /// Where to open it again.
    pub fn hint(self) -> &'static str {
        match self {
            TargetKind::ShellProfile => "Open it again from the new tab menu.",
            TargetKind::Container => "Open it again from Containers.",
            TargetKind::Discovered => "Open it again from Discover hosts.",
        }
    }
}

/// What one live local pane is, for every way the app writes a pane down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginRecord {
    /// A plain shell: restores as a fresh shell in `cwd`.
    Local { cwd: Option<String> },
    /// A local bookmark: reopened by id.
    Bookmark { id: String, label: String },
    /// A shell with no address in a file: restored as a placeholder naming it.
    Target { kind: TargetKind, label: String },
}

/// The one decision. `bookmark_id` is the pane's live bookmark (`PaneState::live_bookmark_id`).
pub fn origin_record(
    origin: &LocalOrigin,
    bookmark_id: Option<&str>,
    open_label: &str,
    cwd: Option<String>,
) -> OriginRecord {
    // A bookmark's id outranks everything: reconnect, tint and layouts already use it.
    if let Some(id) = bookmark_id {
        return OriginRecord::Bookmark {
            id: id.to_string(),
            label: open_label.to_string(),
        };
    }
    match origin {
        LocalOrigin::DefaultShell => OriginRecord::Local { cwd },
        LocalOrigin::ShellProfile { name } => OriginRecord::Target {
            kind: TargetKind::ShellProfile,
            label: name.clone(),
        },
        LocalOrigin::Container { target } => OriginRecord::Target {
            kind: TargetKind::Container,
            label: target.clone(),
        },
        LocalOrigin::Discovered { target } => OriginRecord::Target {
            kind: TargetKind::Discovered,
            label: target.clone(),
        },
    }
}

impl LocalOrigin {
    /// The host name a session log and its file name carry: `local` for a shell on this
    /// machine, `docker:web`, `wsl:Ubuntu`, `ssm:i-0abc` for the others.
    pub fn log_host(&self) -> String {
        match self {
            LocalOrigin::DefaultShell | LocalOrigin::ShellProfile { .. } => "local".to_string(),
            LocalOrigin::Container { target } | LocalOrigin::Discovered { target } => {
                // "docker: web" -> "docker:web".
                target.split(": ").collect::<Vec<_>>().join(":")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container() -> LocalOrigin {
        LocalOrigin::Container {
            target: "docker: web".into(),
        }
    }

    fn discovered() -> LocalOrigin {
        LocalOrigin::Discovered {
            target: "ssm: i-0abc".into(),
        }
    }

    #[test]
    fn session_source_of_a_local_bookmark_pane_is_the_bookmark() {
        let r = origin_record(
            &LocalOrigin::DefaultShell,
            Some("bm-1"),
            "dev shell",
            Some("/home/x".into()),
        );
        assert_eq!(
            r,
            OriginRecord::Bookmark {
                id: "bm-1".into(),
                label: "dev shell".into()
            }
        );
    }

    #[test]
    fn a_plain_shell_keeps_its_directory() {
        let r = origin_record(&LocalOrigin::DefaultShell, None, "", Some("/srv".into()));
        assert_eq!(
            r,
            OriginRecord::Local {
                cwd: Some("/srv".into())
            }
        );
    }

    #[test]
    fn session_source_of_container_and_discovered_panes_is_not_plain_local() {
        let c = origin_record(&container(), None, "docker: web", Some("/home/x".into()));
        assert_eq!(
            c,
            OriginRecord::Target {
                kind: TargetKind::Container,
                label: "docker: web".into()
            }
        );
        let d = origin_record(&discovered(), None, "ssm: i-0abc", None);
        assert_eq!(
            d,
            OriginRecord::Target {
                kind: TargetKind::Discovered,
                label: "ssm: i-0abc".into()
            }
        );
        let p = origin_record(
            &LocalOrigin::ShellProfile {
                name: "PowerShell".into(),
            },
            None,
            "PowerShell",
            Some("C:/x".into()),
        );
        assert!(matches!(
            p,
            OriginRecord::Target {
                kind: TargetKind::ShellProfile,
                ..
            }
        ));
    }

    #[test]
    fn log_host_names_the_target() {
        assert_eq!(LocalOrigin::DefaultShell.log_host(), "local");
        assert_eq!(container().log_host(), "docker:web");
        assert_eq!(discovered().log_host(), "ssm:i-0abc");
        assert_eq!(
            LocalOrigin::Discovered {
                target: "wsl: Ubuntu".into()
            }
            .log_host(),
            "wsl:Ubuntu"
        );
        assert_eq!(
            LocalOrigin::ShellProfile { name: "x".into() }.log_host(),
            "local"
        );
    }
}
