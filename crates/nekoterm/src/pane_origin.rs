//! Where a local pane came from, and what each way of remembering a pane makes of it.
//!
//! A local PTY pane can be the default shell, a shell picked from the shell list, a local
//! bookmark, a container shell (`docker exec`, `kubectl exec`) or a discovered host
//! (WSL, an SSM session, Multipass, Lima). Only the bookmark has an address that can be
//! reopened by id. The others are remembered as a [`RestoreTarget`]: structured, validated
//! data (names and ids, never a command line). A restored placeholder offers Reconnect, which
//! rebuilds the command through the same builders and validators the live paths use, so a
//! changed file can at most name another container or host of an allowed kind.
//!
//! [`origin_record`] is the one decision. Session restore, the update restart file and saved
//! layouts all read it, so they cannot disagree about what a pane was. The functions here are
//! pure; `root/layouts.rs` and `root.rs` only move their results into the structures they own.

use nekoterm_core::containers::{AttachTarget, KubeLogOptions};
use nekoterm_core::host_discovery::aws::build_ssm_start_session_args;
use nekoterm_core::host_discovery::{HostConnect, HostPlatform};
use serde::{Deserialize, Serialize};

/// The structured, serialisable identity of a pane that cannot be reopened by id. Names and ids
/// only: no program and no argument list ever comes from a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreTarget {
    /// `docker exec` into a container, by name. `context`: the docker context it was listed
    /// under (absent in files from before contexts were recorded: then it is said to be unknown).
    Docker {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        name: String,
        shell: String,
    },
    /// `kubectl exec` into a pod (and container), under `context` (absent in older files).
    Kubernetes {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        namespace: String,
        pod: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        container: Option<String>,
        shell: String,
    },
    /// `kubectl logs` tailing a pod/container in a Watch-Only tab, under `context`.
    KubernetesLogs {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        namespace: String,
        pod: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        container: Option<String>,
        #[serde(default)]
        follow: bool,
        #[serde(default)]
        timestamps: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail_lines: Option<u32>,
        #[serde(default)]
        previous: bool,
    },
    /// A WSL distribution.
    Wsl { name: String },
    /// A Multipass instance.
    Multipass { name: String },
    /// A Lima instance.
    Lima { name: String },
    /// An AWS SSM session to an instance, with the profile and region the discovery used.
    Ssm {
        instance: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        /// The instance runs Windows (its session is PowerShell). Older files have no such field.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        windows: bool,
    },
    /// A shell from the shell list, by its stable id (`pwsh`, `wsl:Ubuntu`, ...), and the
    /// directory it was in (checked when it is used, like a plain shell's).
    ShellProfile {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// A kind this build does not know (a file from a newer build): kept as a placeholder that
    /// cannot be reconnected, instead of the whole file being refused.
    #[serde(other)]
    Unknown,
}

/// What a restored placeholder says the pane was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    ShellProfile,
    Container,
    Discovered,
    Unknown,
}

impl TargetKind {
    /// What the placeholder says the pane was.
    pub fn noun(self) -> &'static str {
        match self {
            TargetKind::ShellProfile => "A shell from the shell list",
            TargetKind::Container => "A container shell",
            TargetKind::Discovered => "A discovered host",
            TargetKind::Unknown => "A session this version does not know",
        }
    }
}

impl RestoreTarget {
    pub fn kind(&self) -> TargetKind {
        match self {
            RestoreTarget::Docker { .. }
            | RestoreTarget::Kubernetes { .. }
            | RestoreTarget::KubernetesLogs { .. } => TargetKind::Container,
            RestoreTarget::Wsl { .. }
            | RestoreTarget::Multipass { .. }
            | RestoreTarget::Lima { .. }
            | RestoreTarget::Ssm { .. } => TargetKind::Discovered,
            RestoreTarget::ShellProfile { .. } => TargetKind::ShellProfile,
            RestoreTarget::Unknown => TargetKind::Unknown,
        }
    }

    /// What a restored placeholder says it names, written from the target itself (never from a
    /// label in a file): the tool, the name and everything that picks the session.
    pub fn describe(&self) -> String {
        if let Some(a) = self.attach_target() {
            // The same text the attach target gives everywhere (context, container, shell).
            return a.describe();
        }
        if let Some(logs) = self.kube_logs_options() {
            return logs.describe();
        }
        match self {
            RestoreTarget::Docker { .. }
            | RestoreTarget::Kubernetes { .. }
            | RestoreTarget::KubernetesLogs { .. } => String::new(),
            RestoreTarget::Wsl { name } => format!("WSL distribution {name}"),
            RestoreTarget::Multipass { name } => format!("Multipass instance {name}"),
            RestoreTarget::Lima { name } => format!("Lima instance {name}"),
            RestoreTarget::Ssm {
                instance,
                profile,
                region,
                ..
            } => {
                // A profile or region that was not recorded is not an empty one: the session
                // starts with whatever the environment and the AWS config say then, and the text
                // says so.
                let p = match profile.as_deref() {
                    Some(p) => format!(", profile {p}"),
                    None => ", no profile recorded: the AWS default (or AWS_PROFILE) applies"
                        .to_string(),
                };
                let r = match region.as_deref() {
                    Some(r) => format!(", region {r}"),
                    None => {
                        ", no region recorded: the region from the AWS config applies".to_string()
                    }
                };
                format!("AWS SSM instance {instance}{p}{r}")
            }
            RestoreTarget::ShellProfile { id, .. } => format!("shell {id}"),
            RestoreTarget::Unknown => "an unknown kind of target".to_string(),
        }
    }

    /// The host a session log and its file name carry, from the target.
    pub fn log_host(&self) -> String {
        if let Some(a) = self.attach_target() {
            // Written from the whole attach target (context and container included), like the
            // title and the description.
            return a.log_host();
        }
        if let Some(logs) = self.kube_logs_options() {
            return logs.log_host();
        }
        match self {
            RestoreTarget::Docker { .. }
            | RestoreTarget::Kubernetes { .. }
            | RestoreTarget::KubernetesLogs { .. } => String::new(),
            RestoreTarget::Wsl { name } => format!("wsl:{name}"),
            RestoreTarget::Multipass { name } => format!("multipass:{name}"),
            RestoreTarget::Lima { name } => format!("lima:{name}"),
            RestoreTarget::Ssm { instance, .. } => format!("ssm:{instance}"),
            RestoreTarget::ShellProfile { .. } | RestoreTarget::Unknown => "local".to_string(),
        }
    }

    /// The target a live container attach had: exactly the attach target, field for field
    /// (context, name, namespace, container, shell), so [`RestoreTarget::attach_target`] gives
    /// it back unchanged.
    pub fn from_attach(t: &AttachTarget) -> RestoreTarget {
        match t {
            AttachTarget::Docker {
                context,
                name,
                shell,
            } => RestoreTarget::Docker {
                context: context.clone(),
                name: name.clone(),
                shell: shell.clone(),
            },
            AttachTarget::Kubernetes {
                context,
                namespace,
                pod,
                container,
                shell,
            } => RestoreTarget::Kubernetes {
                context: context.clone(),
                namespace: namespace.clone(),
                pod: pod.clone(),
                container: container.clone(),
                shell: shell.clone(),
            },
        }
    }

    /// The attach target for a container target (`containers::attach_spawn_spec` validates it).
    pub fn attach_target(&self) -> Option<AttachTarget> {
        match self {
            RestoreTarget::Docker {
                context,
                name,
                shell,
            } => Some(AttachTarget::Docker {
                context: context.clone(),
                name: name.clone(),
                shell: shell.clone(),
            }),
            RestoreTarget::Kubernetes {
                context,
                namespace,
                pod,
                container,
                shell,
            } => Some(AttachTarget::Kubernetes {
                context: context.clone(),
                namespace: namespace.clone(),
                pod: pod.clone(),
                container: container.clone(),
                shell: shell.clone(),
            }),
            _ => None,
        }
    }

    /// Build a [`RestoreTarget::KubernetesLogs`] from live [`KubeLogOptions`].
    pub fn from_kube_logs(opts: &KubeLogOptions) -> RestoreTarget {
        RestoreTarget::KubernetesLogs {
            context: opts.context.clone(),
            namespace: opts.namespace.clone(),
            pod: opts.pod.clone(),
            container: opts.container.clone(),
            follow: opts.follow,
            timestamps: opts.timestamps,
            tail_lines: opts.tail_lines,
            previous: opts.previous,
        }
    }

    /// Extract [`KubeLogOptions`] from a [`RestoreTarget::KubernetesLogs`] (`logs_spawn_spec`
    /// validates it before starting).
    pub fn kube_logs_options(&self) -> Option<KubeLogOptions> {
        match self {
            RestoreTarget::KubernetesLogs {
                context,
                namespace,
                pod,
                container,
                follow,
                timestamps,
                tail_lines,
                previous,
            } => Some(KubeLogOptions {
                context: context.clone(),
                namespace: namespace.clone(),
                pod: pod.clone(),
                container: container.clone(),
                follow: *follow,
                timestamps: *timestamps,
                tail_lines: *tail_lines,
                previous: *previous,
            }),
            _ => None,
        }
    }

    /// The connect description of a discovered-host target, built the way discovery builds it
    /// (`host_discovery::local_spawn_spec` still validates it before anything starts).
    pub fn host_connect(&self) -> Option<HostConnect> {
        let (program, args) = match self {
            RestoreTarget::Wsl { name } => ("wsl.exe", nekoterm_core::shell::wsl_args(name)),
            RestoreTarget::Multipass { name } => {
                ("multipass", vec!["shell".to_string(), name.clone()])
            }
            RestoreTarget::Lima { name } => ("limactl", vec!["shell".to_string(), name.clone()]),
            RestoreTarget::Ssm {
                instance,
                profile,
                region,
                ..
            } => (
                "aws",
                build_ssm_start_session_args(instance, profile.as_deref(), region.as_deref())
                    .ok()?,
            ),
            _ => return None,
        };
        Some(HostConnect::LocalPty {
            program: program.to_string(),
            args,
        })
    }

    /// What the far side runs: only an SSM instance can say it is Windows.
    pub fn platform(&self) -> HostPlatform {
        match self {
            RestoreTarget::Ssm { windows: true, .. } => HostPlatform::Windows,
            _ => HostPlatform::Unix,
        }
    }

    /// The target a live discovered-host connect had. Only a connect that rebuilds to exactly
    /// itself counts, so what is kept is what [`RestoreTarget::host_connect`] would start.
    pub fn from_connect(c: &HostConnect, platform: HostPlatform) -> Option<RestoreTarget> {
        let HostConnect::LocalPty { program, args } = c else {
            return None;
        };
        let t = match (program.as_str(), args.as_slice()) {
            ("wsl.exe", [d, n, cd, home]) if d == "-d" && cd == "--cd" && home == "~" => {
                RestoreTarget::Wsl { name: n.clone() }
            }
            ("multipass", [s, n]) if s == "shell" => RestoreTarget::Multipass { name: n.clone() },
            ("limactl", [s, n]) if s == "shell" => RestoreTarget::Lima { name: n.clone() },
            ("aws", [a, b, c, id, rest @ ..])
                if a == "ssm" && b == "start-session" && c == "--target" =>
            {
                let mut profile = None;
                let mut region = None;
                for pair in rest.chunks(2) {
                    match pair {
                        [f, v] if f == "--profile" => profile = Some(v.clone()),
                        [f, v] if f == "--region" => region = Some(v.clone()),
                        _ => return None,
                    }
                }
                RestoreTarget::Ssm {
                    instance: id.clone(),
                    profile,
                    region,
                    windows: platform == HostPlatform::Windows,
                }
            }
            _ => return None,
        };
        (t.host_connect().as_ref() == Some(c)).then_some(t)
    }
}

/// A WSL entry of the shell list, as the discovered host it is: the same target, so the same
/// arguments, tab title, restore kind and log host as the discovery dialog gives that distro.
/// None for any other shell, or a distro name discovery would not open.
pub fn wsl_profile_target(p: &nekoterm_core::shell::ShellProfile) -> Option<RestoreTarget> {
    if p.kind != nekoterm_core::shell::ShellKind::Wsl {
        return None;
    }
    let name = p.id.strip_prefix("wsl:")?;
    let t = RestoreTarget::Wsl {
        name: name.to_string(),
    };
    let c = t.host_connect()?;
    nekoterm_core::host_discovery::local_spawn_spec(&c, 80, 24).ok()?;
    Some(t)
}

/// The shell kind of a discovered host's local pane: the program decides for WSL, the instance's
/// platform for a session started through the AWS CLI.
pub fn discovered_shell_kind(
    program: &str,
    platform: HostPlatform,
) -> nekoterm_core::shell::ShellKind {
    use nekoterm_core::shell::ShellKind;
    if program.eq_ignore_ascii_case("wsl.exe") {
        ShellKind::Wsl
    } else if platform == HostPlatform::Windows {
        ShellKind::PowerShell
    } else {
        ShellKind::Posix
    }
}

/// What opened a local pane. The bookmark a pane came from is not here: `PaneState` already
/// holds it (`bookmark_id`), and a second copy could disagree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LocalOrigin {
    /// The default shell, or a command-line / deep-link shell. Starts fresh anywhere.
    #[default]
    DefaultShell,
    /// A shell picked from the shell list; `name` is the list's name for it.
    ShellProfile { id: String, name: String },
    /// A container shell; `title` is what the attach command called it (`docker: web`).
    Container {
        target: RestoreTarget,
        title: String,
    },
    /// A discovered host; `title` is what its connect command called it (`wsl: Ubuntu`).
    Discovered {
        target: RestoreTarget,
        title: String,
    },
}

impl LocalOrigin {
    /// Whether this local pane runs directly in the host OS filesystem and is eligible for
    /// clickable `file[:line[:col]]` links. WSL distros (`wsl:*`), containers, and discovered
    /// hosts run inside separate filesystem namespaces and must never resolve output paths
    /// against the host filesystem.
    pub fn allows_local_file_links(&self) -> bool {
        match self {
            LocalOrigin::DefaultShell => true,
            LocalOrigin::ShellProfile { id, .. } => !id.starts_with("wsl:"),
            LocalOrigin::Container { .. } | LocalOrigin::Discovered { .. } => false,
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
    /// A shell with no address in a file: restored as a placeholder naming it, which can
    /// rebuild it on Reconnect.
    Target {
        target: RestoreTarget,
        label: String,
    },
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
        LocalOrigin::ShellProfile { id, name } => OriginRecord::Target {
            // The directory the shell is in now comes back with it, as a plain shell's does.
            target: RestoreTarget::ShellProfile {
                id: id.clone(),
                cwd,
            },
            label: name.clone(),
        },
        LocalOrigin::Container { target, title } | LocalOrigin::Discovered { target, title } => {
            OriginRecord::Target {
                target: target.clone(),
                label: title.clone(),
            }
        }
    }
}

impl LocalOrigin {
    /// The host name a session log and its file name carry: `local` for a shell on this
    /// machine, `docker:web`, `wsl:Ubuntu`, `ssm:i-0abc` for the others.
    pub fn log_host(&self) -> String {
        match self {
            LocalOrigin::DefaultShell | LocalOrigin::ShellProfile { .. } => "local".to_string(),
            // From the target, never the display title (an EC2 Name tag, "Ubuntu").
            LocalOrigin::Container { target, .. } | LocalOrigin::Discovered { target, .. } => {
                target.log_host()
            }
        }
    }
}

impl LocalOrigin {
    /// What a plain split of a pane with this origin opens (`tab_label::split_target`): the pane's
    /// own target again, like an SSH split opens the same host. The default shell opens the
    /// default shell.
    pub fn split_origin(&self) -> crate::tab_label::SplitOrigin {
        use crate::tab_label::SplitOrigin;
        match self {
            LocalOrigin::DefaultShell => SplitOrigin::DefaultShell,
            LocalOrigin::ShellProfile { .. } => SplitOrigin::Shell,
            LocalOrigin::Container { .. } => SplitOrigin::Container,
            LocalOrigin::Discovered { .. } => SplitOrigin::Host,
        }
    }

    /// The target a split reopens, `None` for the default shell. It still goes through
    /// [`check_target`] and the live builders before anything starts.
    pub fn split_restore_target(&self) -> Option<RestoreTarget> {
        match self {
            LocalOrigin::DefaultShell => None,
            LocalOrigin::ShellProfile { id, .. } => Some(RestoreTarget::ShellProfile {
                id: id.clone(),
                cwd: None,
            }),
            LocalOrigin::Container { target, .. } | LocalOrigin::Discovered { target, .. } => {
                Some(target.clone())
            }
        }
    }
}

/// Whether a restored target may be rebuilt: the same validators the live paths use. The
/// `Err` text is what the placeholder says; a target that fails offers only Close.
pub fn check_target(t: &RestoreTarget) -> Result<(), String> {
    if matches!(t, RestoreTarget::Unknown) {
        return Err("This kind of session is not known to this version of NekoTerm.".to_string());
    }
    if let Some(a) = t.attach_target() {
        return nekoterm_core::containers::attach_spawn_spec(&a, 80, 24)
            .map(|_| ())
            .map_err(|e| {
                format!("This container target is not valid, so it cannot be opened: {e}.")
            });
    }
    if let RestoreTarget::ShellProfile { id, .. } = t {
        // The id is only compared with the shell list (`unix:/bin/zsh`, `wsl:Ubuntu`); it is never
        // run, so only its size and control characters are checked.
        let ok = !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control);
        return if ok {
            Ok(())
        } else {
            Err("This shell id is not valid, so it cannot be opened.".to_string())
        };
    }
    match t.host_connect() {
        Some(c) => nekoterm_core::host_discovery::local_spawn_spec(&c, 80, 24)
            .map(|_| ())
            .map_err(|e| format!("This host target is not valid, so it cannot be opened: {e}.")),
        None => Err("This host target is not valid, so it cannot be opened.".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::containers::attach_spawn_spec;
    use nekoterm_core::host_discovery::local_spawn_spec;

    /// Audit 3 M-07: a restored SSM tab with no profile or region recorded says that the default
    /// profile and the AWS config region apply, as a restored container tab says its context.
    #[test]
    fn a_restored_ssm_target_without_profile_or_region_says_the_defaults_apply() {
        let t = RestoreTarget::Ssm {
            instance: "i-0abc12345".into(),
            profile: None,
            region: None,
            windows: false,
        };
        let text = t.describe();
        assert!(text.contains("no profile recorded"), "{text}");
        assert!(text.contains("no region recorded"), "{text}");
        let t = RestoreTarget::Ssm {
            instance: "i-0abc12345".into(),
            profile: Some("team-a".into()),
            region: Some("eu-west-1".into()),
            windows: false,
        };
        assert_eq!(
            t.describe(),
            "AWS SSM instance i-0abc12345, profile team-a, region eu-west-1"
        );
    }

    /// Audit 3 M-15: an SSM session to a Windows instance is a PowerShell session, and the
    /// target remembers it across a restart.
    #[test]
    fn ssm_to_a_windows_instance_is_a_powershell_pane_and_is_remembered() {
        use nekoterm_core::shell::ShellKind;
        assert_eq!(
            discovered_shell_kind("aws", HostPlatform::Windows),
            ShellKind::PowerShell
        );
        assert_eq!(
            discovered_shell_kind("aws", HostPlatform::Unix),
            ShellKind::Posix
        );
        assert_eq!(
            discovered_shell_kind("wsl.exe", HostPlatform::Unix),
            ShellKind::Wsl
        );
        let c = HostConnect::LocalPty {
            program: "aws".into(),
            args: build_ssm_start_session_args("i-0abc12345", None, None).expect("args"),
        };
        let t = RestoreTarget::from_connect(&c, HostPlatform::Windows).expect("target");
        assert_eq!(t.platform(), HostPlatform::Windows);
        assert_eq!(t.host_connect().as_ref(), Some(&c));
        let json = serde_json::to_string(&t).expect("json");
        let back: RestoreTarget = serde_json::from_str(&json).expect("back");
        assert_eq!(back.platform(), HostPlatform::Windows);
        // A file written before the field existed is a Unix instance.
        let old: RestoreTarget =
            serde_json::from_str(r#"{"kind":"ssm","instance":"i-0abc12345"}"#).expect("old");
        assert_eq!(old.platform(), HostPlatform::Unix);
        assert!(
            !serde_json::to_string(&old)
                .expect("json")
                .contains("windows")
        );
    }

    #[test]
    fn a_wsl_shell_list_entry_is_the_discovered_distro() {
        let profile = |id: &str, kind| nekoterm_core::shell::ShellProfile {
            id: id.into(),
            name: "Ubuntu (WSL)".into(),
            exec: r"C:\Windows\System32\wsl.exe".into(),
            args: nekoterm_core::shell::wsl_args("Ubuntu"),
            kind,
        };
        let p = profile("wsl:Ubuntu", nekoterm_core::shell::ShellKind::Wsl);
        let t = wsl_profile_target(&p).expect("target");
        assert_eq!(
            t,
            RestoreTarget::Wsl {
                name: "Ubuntu".into()
            }
        );
        let c = t.host_connect().expect("connect");
        let HostConnect::LocalPty { args, .. } = &c else {
            panic!("local pty");
        };
        assert_eq!(args, &p.args);
        assert_eq!(RestoreTarget::from_connect(&c, HostPlatform::Unix), Some(t));
        assert_eq!(
            wsl_profile_target(&profile("pwsh", nekoterm_core::shell::ShellKind::Wsl)),
            None
        );
        assert_eq!(
            wsl_profile_target(&profile("wsl:x", nekoterm_core::shell::ShellKind::Posix)),
            None
        );
        assert_eq!(
            wsl_profile_target(&profile("wsl:-evil", nekoterm_core::shell::ShellKind::Wsl)),
            None
        );
    }

    fn docker() -> RestoreTarget {
        RestoreTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        }
    }

    fn container() -> LocalOrigin {
        LocalOrigin::Container {
            target: docker(),
            title: "docker: web".into(),
        }
    }

    fn ssm() -> RestoreTarget {
        RestoreTarget::Ssm {
            instance: "i-0abc12345".into(),
            profile: Some("prod".into()),
            region: Some("eu-west-1".into()),
            windows: false,
        }
    }

    fn discovered() -> LocalOrigin {
        LocalOrigin::Discovered {
            target: ssm(),
            title: "ssm: i-0abc12345".into(),
        }
    }

    #[test]
    fn a_split_reopens_the_panes_own_target_and_the_default_shell_stays_default() {
        use crate::tab_label::SplitOrigin;
        assert_eq!(
            LocalOrigin::DefaultShell.split_origin(),
            SplitOrigin::DefaultShell
        );
        assert_eq!(LocalOrigin::DefaultShell.split_restore_target(), None);
        let shell = LocalOrigin::ShellProfile {
            id: "pwsh".into(),
            name: "PowerShell".into(),
        };
        assert_eq!(shell.split_origin(), SplitOrigin::Shell);
        assert_eq!(
            shell.split_restore_target(),
            Some(RestoreTarget::ShellProfile {
                id: "pwsh".into(),
                cwd: None
            })
        );
        assert_eq!(container().split_origin(), SplitOrigin::Container);
        assert_eq!(container().split_restore_target(), Some(docker()));
        assert_eq!(discovered().split_origin(), SplitOrigin::Host);
        assert_eq!(discovered().split_restore_target(), Some(ssm()));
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
                target: docker(),
                label: "docker: web".into()
            }
        );
        let d = origin_record(&discovered(), None, "ssm: i-0abc12345", None);
        assert_eq!(
            d,
            OriginRecord::Target {
                target: ssm(),
                label: "ssm: i-0abc12345".into()
            }
        );
        let p = origin_record(
            &LocalOrigin::ShellProfile {
                id: "pwsh".into(),
                name: "PowerShell".into(),
            },
            None,
            "PowerShell",
            Some("C:/x".into()),
        );
        assert_eq!(
            p,
            OriginRecord::Target {
                // The shell's directory is kept (audit 3 M-11).
                target: RestoreTarget::ShellProfile {
                    id: "pwsh".into(),
                    cwd: Some("C:/x".into())
                },
                label: "PowerShell".into()
            }
        );
    }

    #[test]
    fn log_host_names_the_target() {
        assert_eq!(LocalOrigin::DefaultShell.log_host(), "local");
        assert_eq!(container().log_host(), "docker:web");
        assert_eq!(discovered().log_host(), "ssm:i-0abc12345");
        assert_eq!(
            LocalOrigin::Discovered {
                target: RestoreTarget::Wsl {
                    name: "Ubuntu".into()
                },
                title: "wsl: Ubuntu".into()
            }
            .log_host(),
            "wsl:Ubuntu"
        );
    }

    #[test]
    fn the_log_host_names_the_context_and_container_and_stays_a_valid_file_name() {
        let k = RestoreTarget::Kubernetes {
            context: Some("arn:aws:eks:eu-west-1:123456789012:cluster/prod".into()),
            namespace: "shop".into(),
            pod: "api-0".into(),
            container: Some("sidecar".into()),
            shell: "/bin/sh".into(),
        };
        let h = k.log_host();
        assert!(
            h.contains("shop/api-0/sidecar") && h.contains("cluster/prod"),
            "{h}"
        );
        // As a file name it keeps the pod and container, and has no separator.
        let stem = crate::streams::logging::clean_part(&h);
        assert!(stem.contains("api-0_sidecar"), "{stem}");
        assert!(
            !stem.contains('/') && !stem.contains(':') && !stem.contains('\\'),
            "{stem}"
        );
        let d = RestoreTarget::Docker {
            context: Some("desktop-linux".into()),
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        assert!(d.log_host().contains("desktop-linux"), "{}", d.log_host());
        // Without a context the log host is what it was.
        assert_eq!(docker().log_host(), "docker:web");
    }

    #[test]
    fn the_log_host_comes_from_the_target_not_the_display_title() {
        // The discovery dialog titles an EC2 host by its Name tag.
        let o = LocalOrigin::Discovered {
            target: ssm(),
            title: "Ubuntu".into(),
        };
        assert_eq!(o.log_host(), "ssm:i-0abc12345");
        let k = LocalOrigin::Container {
            target: RestoreTarget::Kubernetes {
                context: None,
                namespace: "prod".into(),
                pod: "api-0".into(),
                container: None,
                shell: "sh".into(),
            },
            title: "anything: at all".into(),
        };
        assert_eq!(k.log_host(), "k8s:prod/api-0");
    }

    #[test]
    fn the_description_comes_from_the_target() {
        let d = ssm().describe();
        assert!(d.contains("i-0abc12345") && d.contains("prod") && d.contains("eu-west-1"));
        let k = RestoreTarget::Kubernetes {
            context: None,
            namespace: "prod".into(),
            pod: "api-0".into(),
            container: Some("app".into()),
            shell: "/bin/bash".into(),
        };
        let d = k.describe();
        assert!(d.contains("prod/api-0") && d.contains("app") && d.contains("/bin/bash"));
        assert!(d.contains("context"));
        assert!(docker().describe().contains("/bin/sh"));
    }

    #[test]
    fn a_restored_container_target_rebuilds_the_live_argv() {
        // The restore target is the attach target field for field, with and without a context:
        // the argv and the title come back the same.
        for context in [None, Some("prod-cluster".to_string())] {
            let docker_ctx = context.as_ref().map(|_| "desktop-linux".to_string());
            for live in [
                AttachTarget::Docker {
                    context: docker_ctx.clone(),
                    name: "web".into(),
                    shell: "/bin/sh".into(),
                },
                AttachTarget::Kubernetes {
                    context: context.clone(),
                    namespace: "prod".into(),
                    pod: "api-0".into(),
                    container: Some("app".into()),
                    shell: "/bin/bash".into(),
                },
            ] {
                let t = RestoreTarget::from_attach(&live);
                let back = t.attach_target().expect("container");
                assert_eq!(back, live);
                assert_eq!(
                    attach_spawn_spec(&back, 80, 24).map(|(s, t)| (s.exec, s.args, t)),
                    attach_spawn_spec(&live, 80, 24).map(|(s, t)| (s.exec, s.args, t))
                );
            }
        }
    }

    #[test]
    fn a_container_origin_record_keeps_its_context_through_the_file() {
        let pinned = RestoreTarget::Kubernetes {
            context: Some("arn:aws:eks:eu-west-1:123456789012:cluster/prod".into()),
            namespace: "shop".into(),
            pod: "api-0".into(),
            container: Some("sidecar".into()),
            shell: "/bin/sh".into(),
        };
        let origin = LocalOrigin::Container {
            target: pinned.clone(),
            title: "k8s: shop/api-0/sidecar @ prod".into(),
        };
        let OriginRecord::Target { target, .. } = origin_record(&origin, None, "x", None) else {
            panic!("a container pane is a target record");
        };
        let s = serde_json::to_string(&target).expect("json");
        assert!(s.contains("cluster/prod"), "{s}");
        let back = serde_json::from_str::<RestoreTarget>(&s).expect("parse");
        assert_eq!(back, pinned);
        // The Reconnect command names the same context, container and namespace.
        let (spec, title) =
            attach_spawn_spec(&back.attach_target().expect("container"), 80, 24).expect("valid");
        assert!(spec.args.windows(2).any(|w| w
            == [
                "--context",
                "arn:aws:eks:eu-west-1:123456789012:cluster/prod"
            ]));
        assert!(spec.args.windows(2).any(|w| w == ["-c", "sidecar"]));
        assert!(title.contains("cluster/prod"), "{title}");
        assert!(back.describe().contains("cluster/prod"));
    }

    #[test]
    fn an_old_container_record_without_a_context_loads_and_says_it_is_unknown() {
        // Written by the build before contexts were recorded.
        for old in [
            r#"{"kind":"docker","name":"web","shell":"/bin/sh"}"#,
            r#"{"kind":"kubernetes","namespace":"shop","pod":"api-0","container":"app","shell":"/bin/sh"}"#,
            r#"{"kind":"kubernetes","namespace":"shop","pod":"api-0","shell":"/bin/sh"}"#,
        ] {
            let t = serde_json::from_str::<RestoreTarget>(old).expect(old);
            let a = t.attach_target().expect("container");
            assert_eq!(a.context(), None);
            assert!(check_target(&t).is_ok(), "{old}");
            let d = t.describe();
            assert!(d.contains("context not recorded"), "{d}");
            let (spec, title) = attach_spawn_spec(&a, 80, 24).expect("valid");
            assert!(!spec.args.iter().any(|x| x == "--context"), "{old}");
            assert!(title.contains("current context"), "{title}");
            // Written back, it stays without a context (nothing is guessed).
            assert!(!serde_json::to_string(&t).expect("json").contains("context"));
        }
    }

    #[test]
    fn a_restored_discovered_target_rebuilds_the_live_connect() {
        let live = [
            HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: nekoterm_core::shell::wsl_args("Ubuntu"),
            },
            HostConnect::LocalPty {
                program: "multipass".into(),
                args: vec!["shell".into(), "vm1".into()],
            },
            HostConnect::LocalPty {
                program: "limactl".into(),
                args: vec!["shell".into(), "default".into()],
            },
            HostConnect::LocalPty {
                program: "aws".into(),
                args: build_ssm_start_session_args("i-0abc12345", Some("prod"), Some("eu-west-1"))
                    .expect("args"),
            },
            HostConnect::LocalPty {
                program: "aws".into(),
                args: build_ssm_start_session_args("i-0abc12345", None, None).expect("args"),
            },
        ];
        for c in live {
            let t = RestoreTarget::from_connect(&c, HostPlatform::Unix).expect("target");
            assert_eq!(t.kind(), TargetKind::Discovered);
            let back = t.host_connect().expect("connect");
            assert_eq!(back, c);
            assert_eq!(
                local_spawn_spec(&back, 80, 24).map(|(s, t)| (s.exec, s.args, t)),
                local_spawn_spec(&c, 80, 24).map(|(s, t)| (s.exec, s.args, t))
            );
        }
        // Anything that is not one of the four allowed shapes is not remembered.
        let other = HostConnect::LocalPty {
            program: "sh".into(),
            args: vec!["-c".into(), "x".into()],
        };
        assert_eq!(
            RestoreTarget::from_connect(&other, HostPlatform::Unix),
            None
        );
        // A WSL command with anything after the known arguments is not that distro.
        let extra = HostConnect::LocalPty {
            program: "wsl.exe".into(),
            args: [
                nekoterm_core::shell::wsl_args("Ubuntu"),
                vec!["--exec".into()],
            ]
            .concat(),
        };
        assert_eq!(
            RestoreTarget::from_connect(&extra, HostPlatform::Unix),
            None
        );
    }

    #[test]
    fn a_tampered_target_with_an_option_name_is_refused() {
        for bad in ["--privileged", "-it", "-v/:/host"] {
            let d = RestoreTarget::Docker {
                context: None,
                name: bad.into(),
                shell: "/bin/sh".into(),
            };
            let a = d.attach_target().expect("container");
            assert!(attach_spawn_spec(&a, 80, 24).is_err(), "{bad}");
            let k = RestoreTarget::Kubernetes {
                context: None,
                namespace: "prod".into(),
                pod: bad.into(),
                container: None,
                shell: "/bin/sh".into(),
            };
            let a = k.attach_target().expect("container");
            assert!(attach_spawn_spec(&a, 80, 24).is_err(), "{bad}");
            for t in [
                RestoreTarget::Wsl { name: bad.into() },
                RestoreTarget::Multipass { name: bad.into() },
                RestoreTarget::Lima { name: bad.into() },
            ] {
                let c = t.host_connect().expect("connect");
                assert!(local_spawn_spec(&c, 80, 24).is_err(), "{t:?}");
            }
        }
        // A shell that is an option, and an AWS option smuggled in as a profile or instance.
        let d = RestoreTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "-x".into(),
        };
        assert!(attach_spawn_spec(&d.attach_target().expect("container"), 80, 24).is_err());
        for t in [
            RestoreTarget::Ssm {
                instance: "i-0abc12345".into(),
                profile: Some("--endpoint-url".into()),
                region: None,
                windows: false,
            },
            RestoreTarget::Ssm {
                instance: "--target".into(),
                profile: None,
                region: None,
                windows: false,
            },
        ] {
            assert_eq!(t.host_connect(), None, "{t:?}");
        }
        for t in [
            RestoreTarget::Docker {
                context: None,
                name: "--privileged".into(),
                shell: "/bin/sh".into(),
            },
            RestoreTarget::Wsl { name: "-it".into() },
            RestoreTarget::ShellProfile {
                id: "a\nb".into(),
                cwd: None,
            },
            RestoreTarget::ShellProfile {
                id: String::new(),
                cwd: None,
            },
        ] {
            assert!(check_target(&t).is_err(), "{t:?}");
        }
        for t in [
            docker(),
            ssm(),
            RestoreTarget::ShellProfile {
                id: "wsl:Ubuntu".into(),
                cwd: None,
            },
            RestoreTarget::ShellProfile {
                id: "unix:/bin/zsh".into(),
                cwd: None,
            },
        ] {
            assert!(check_target(&t).is_ok(), "{t:?}");
        }
    }

    #[test]
    fn restore_targets_round_trip_and_an_unknown_kind_is_refused() {
        for t in [
            docker(),
            ssm(),
            RestoreTarget::ShellProfile {
                id: "pwsh".into(),
                cwd: Some("C:/work".into()),
            },
            RestoreTarget::Kubernetes {
                context: None,
                namespace: "a".into(),
                pod: "b".into(),
                container: None,
                shell: "sh".into(),
            },
        ] {
            let s = serde_json::to_string(&t).expect("json");
            assert_eq!(serde_json::from_str::<RestoreTarget>(&s).expect("parse"), t);
        }
        // A kind from a newer build is kept as Unknown (nothing from it is ever run).
        let u = serde_json::from_str::<RestoreTarget>(r#"{"kind":"exec","argv":["sh"]}"#)
            .expect("parses");
        assert_eq!(u, RestoreTarget::Unknown);
        assert!(check_target(&u).is_err());
        assert_eq!(u.attach_target(), None);
        assert_eq!(u.host_connect(), None);
        // A file from before the directory was kept still reads.
        let old = serde_json::from_str::<RestoreTarget>(r#"{"kind":"shell_profile","id":"pwsh"}"#)
            .expect("parses");
        assert_eq!(
            old,
            RestoreTarget::ShellProfile {
                id: "pwsh".into(),
                cwd: None
            }
        );
    }

    #[test]
    fn local_origin_allows_local_file_links_only_for_host_shells_never_wsl_or_containers() {
        assert!(LocalOrigin::DefaultShell.allows_local_file_links());
        assert!(
            LocalOrigin::ShellProfile {
                id: "bash".into(),
                name: "Bash".into(),
            }
            .allows_local_file_links()
        );
        assert!(
            !LocalOrigin::ShellProfile {
                id: "wsl:Ubuntu".into(),
                name: "Ubuntu".into(),
            }
            .allows_local_file_links()
        );
        assert!(
            !LocalOrigin::Container {
                target: RestoreTarget::Docker {
                    context: None,
                    name: "web".into(),
                    shell: "sh".into(),
                },
                title: "docker: web".into(),
            }
            .allows_local_file_links()
        );
        assert!(
            !LocalOrigin::Discovered {
                target: RestoreTarget::Wsl {
                    name: "Ubuntu".into(),
                },
                title: "wsl: Ubuntu".into(),
            }
            .allows_local_file_links()
        );
    }

    #[test]
    fn restore_target_kubernetes_logs_roundtrips_json_and_metadata() {
        let opts = KubeLogOptions {
            context: Some("prod@eks".into()),
            namespace: "shop".into(),
            pod: "api-0".into(),
            container: Some("app".into()),
            follow: true,
            timestamps: true,
            tail_lines: Some(500),
            previous: true,
        };
        let target = RestoreTarget::from_kube_logs(&opts);
        assert_eq!(target.kind(), TargetKind::Container);
        assert_eq!(target.kube_logs_options(), Some(opts.clone()));
        assert_eq!(target.log_host(), "k8s-logs:shop/api-0/app@prod@eks");
        assert!(target.describe().contains("kubectl logs"));

        let json = serde_json::to_string(&target).expect("serialize");
        let back: RestoreTarget = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, target);
    }
}
