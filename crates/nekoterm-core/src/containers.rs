//! Local Docker & Kubernetes container discovery and safe `exec` argv builders.
//!
//! Discovery invokes `docker` and `kubectl` directly (`platform::child_command`, never a shell),
//! enforces a 4s wall-clock timeout and a 1 MiB stdout cap, and gracefully reports `Unavailable`
//! when a tool is not installed. Identifiers are strictly validated against option injection (`-`
//! prefix) and control/whitespace characters before building `exec` arguments.
//!
//! Where a shell attaches is one value, [`AttachTarget`]: the docker or kubectl context the list
//! was made under (captured first and passed with `--context` to the listing and the attach), the
//! namespace, the container *name* (never the short id) and, for a pod, the chosen container.
//! Only running containers and pods produce one ([`DockerContainer::attach_target`],
//! [`KubePod::attach_choices`]); the tab title and the restored notice are written from it.

use crate::SpawnSpec;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Wall-clock timeout per discovery command.
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum stdout bytes accepted from a discovery command (1 MiB).
pub const MAX_STDOUT_BYTES: usize = 1024 * 1024;
/// Maximum discovered items per runtime to keep UI lists bounded.
pub const MAX_ITEMS: usize = 512;
/// How many rows a parser reads before it stops: one more than [`MAX_ITEMS`], so a list that
/// was cut can be told from one that fit exactly (see [`cap_list`]).
pub const PROBE_ITEMS: usize = MAX_ITEMS + 1;

/// Keep the first [`MAX_ITEMS`] of `list`. Returns whether anything was left out, so a dialog
/// can say "first 512 shown" instead of presenting the cut list as the whole one.
pub fn cap_list<T>(list: &mut Vec<T>) -> bool {
    let cut = list.len() > MAX_ITEMS;
    list.truncate(MAX_ITEMS);
    cut
}

/// The line that says a list was cut (None when it was not).
pub fn cut_notice(cut: bool) -> Option<String> {
    cut.then(|| format!("First {MAX_ITEMS} shown; more exist and are not listed."))
}

/// The shell a container attach starts.
pub const DEFAULT_SHELL: &str = "/bin/sh";

/// `docker ps --format` template: id, names, image, status text, state.
pub const DOCKER_FORMAT: &str = "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.State}}";

/// `kubectl get pods -o custom-columns=` value: namespace, name, phase, container names.
pub const KUBECTL_COLUMNS: &str = "custom-columns=NAMESPACE:.metadata.namespace,NAME:.metadata.name,STATUS:.status.phase,CONTAINERS:.spec.containers[*].name";

/// A docker container name exactly as docker printed it, and only one that passed
/// [`validate_docker_name`]: the one form an attach uses. Display text is kept apart
/// ([`DockerContainer::display_name`]), so a cleaned or cut copy can never be attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerName(String);

impl DockerName {
    /// The name, if docker could have made it; `None` refuses it (never cleaned into another).
    pub fn parse(raw: &str) -> Option<DockerName> {
        validate_docker_name(raw).then(|| DockerName(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A Docker container discovered locally (`docker ps`: running, paused and restarting ones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerContainer {
    /// The docker context the list was made under (`None`: `docker context show` gave none).
    pub context: Option<String>,
    /// The short id: shown and searched, never used to attach.
    pub id: String,
    /// The first name docker gave, exactly as printed and validated: what an attach uses.
    pub name: DockerName,
    /// The same name cleaned for display only (never passed to docker).
    pub display_name: String,
    pub image: String,
    pub status: String,
    /// `{{.State}}`: `running`, `paused`, `restarting`, ...
    pub state: String,
}

impl DockerContainer {
    /// The attach target for this container, or why no shell can be attached.
    pub fn attach_target(&self, shell: &str) -> Result<AttachTarget, String> {
        if self.state != "running" {
            let state = if self.state.is_empty() {
                "in an unknown state"
            } else {
                self.state.as_str()
            };
            return Err(format!(
                "{state}: a shell can be attached only to a running container"
            ));
        }
        Ok(AttachTarget::Docker {
            context: self.context.clone(),
            name: self.name.as_str().to_string(),
            shell: shell.to_string(),
        })
    }
}

/// A Kubernetes pod (and its containers) discovered via `kubectl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KubePod {
    /// The kubectl context the list was made under (`None`: kubectl reported no current context).
    pub context: Option<String>,
    pub namespace: String,
    pub name: String,
    /// The pod phase (`Running`, `Pending`, ...).
    pub status: String,
    pub containers: Vec<String>,
}

impl KubePod {
    /// One attach target per container, in the pod's order, or why no shell can be attached.
    /// Only a `Running` pod is attachable; a pod with several containers is a choice.
    pub fn attach_choices(&self, shell: &str) -> Result<Vec<AttachTarget>, String> {
        if self.status != "Running" {
            let phase = if self.status.is_empty() {
                "Phase unknown"
            } else {
                self.status.as_str()
            };
            return Err(format!(
                "{phase}: a shell can be attached only to a running pod"
            ));
        }
        if self.containers.is_empty() {
            return Err("no container names were listed for this pod".into());
        }
        Ok(self
            .containers
            .iter()
            .map(|c| AttachTarget::Kubernetes {
                context: self.context.clone(),
                namespace: self.namespace.clone(),
                pod: self.name.clone(),
                container: Some(c.clone()),
                shell: shell.to_string(),
            })
            .collect())
    }
}

/// Availability / error status of a local container CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    Ok,
    Unavailable,
    Error(String),
}

/// Combined local container discovery snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryResult {
    pub docker_status: ToolStatus,
    /// The docker context the docker list was made under.
    pub docker_context: Option<String>,
    /// Whether `DOCKER_HOST` was set when the list was made (shown with a `default` context).
    pub docker_host_set: bool,
    pub docker: Vec<DockerContainer>,
    /// More containers exist than `docker` holds (the list was cut at [`MAX_ITEMS`]).
    pub docker_cut: bool,
    pub kube_status: ToolStatus,
    /// The kubectl context the pod list was made under.
    pub kube_context: Option<String>,
    pub kube: Vec<KubePod>,
    /// More pods exist than `kube` holds (the list was cut at [`MAX_ITEMS`]).
    pub kube_cut: bool,
}

/// Where a container shell attaches: the one value the listing builds, the attach runs, the pane
/// origin keeps, and the title and the Reconnect notice are written from.
///
/// `context: None` means the context is not known (a target saved before contexts were recorded,
/// or a tool that reported no current one): no `--context` is passed, so the tool's current
/// context applies, and the title and description say so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachTarget {
    /// `docker exec` by container name (never by id: an id changes when a container is
    /// recreated).
    Docker {
        context: Option<String>,
        name: String,
        shell: String,
    },
    /// `kubectl exec` into a pod; `container: None` only for a target saved before the container
    /// was recorded (kubectl then picks the pod's default container).
    Kubernetes {
        context: Option<String>,
        namespace: String,
        pod: String,
        container: Option<String>,
        shell: String,
    },
}

impl AttachTarget {
    /// The context this target pins, if known.
    pub fn context(&self) -> Option<&str> {
        match self {
            AttachTarget::Docker { context, .. } | AttachTarget::Kubernetes { context, .. } => {
                context.as_deref()
            }
        }
    }

    /// The tab title: tool, what it attaches to, and the context (`@ current context` when not
    /// known). Every part is sanitised; the names come from tool output. A docker `default`
    /// context says when `DOCKER_HOST` is set (it then picks the daemon), never its value.
    pub fn title(&self) -> String {
        self.title_with(docker_host_set())
    }

    /// [`AttachTarget::title`] with whether `DOCKER_HOST` is set given (pure, for tests).
    pub fn title_with(&self, docker_host_set: bool) -> String {
        match self {
            AttachTarget::Docker { context, name, .. } => {
                let ctx = docker_context_label(context.as_deref(), docker_host_set);
                format!("docker: {} @ {ctx}", sanitize_text(name, 64))
            }
            AttachTarget::Kubernetes {
                context,
                namespace,
                pod,
                container,
                ..
            } => {
                let ctx = match context {
                    Some(c) => sanitize_text(c, 48),
                    None => "current context".to_string(),
                };
                let c = container
                    .as_deref()
                    .map(|c| format!("/{}", sanitize_text(c, 32)))
                    .unwrap_or_default();
                format!(
                    "k8s: {}/{}{c} @ {ctx}",
                    sanitize_text(namespace, 32),
                    sanitize_text(pod, 64)
                )
            }
        }
    }

    /// The host a session log and its file name carry: every field that picks the session, the
    /// context last (`k8s:shop/api-0/app@prod`, `docker:web@desktop-linux`; no `@` part when the
    /// context is not known). The log file name cleans it (`:`, `/`, `@` become `_`) and cuts it
    /// from the end, so a long context is what is cut first.
    pub fn log_host(&self) -> String {
        let at = self
            .context()
            .map(|c| format!("@{}", sanitize_text(c, 128)))
            .unwrap_or_default();
        match self {
            AttachTarget::Docker { name, .. } => {
                format!("docker:{}{at}", sanitize_text(name, 128))
            }
            AttachTarget::Kubernetes {
                namespace,
                pod,
                container,
                ..
            } => {
                let c = container
                    .as_deref()
                    .map(|c| format!("/{}", sanitize_text(c, 64)))
                    .unwrap_or_default();
                format!(
                    "k8s:{}/{}{c}{at}",
                    sanitize_text(namespace, 64),
                    sanitize_text(pod, 128)
                )
            }
        }
    }

    /// What a restored placeholder says the target is: everything that picks the session,
    /// including an unknown context, and what happens when the name no longer exists.
    pub fn describe(&self) -> String {
        match self {
            AttachTarget::Docker {
                context,
                name,
                shell,
            } => {
                let ctx = match context {
                    Some(c) => format!("docker context {c}"),
                    None => "docker context not recorded, so the current one applies".into(),
                };
                format!(
                    "docker container {name}, shell {shell}, {ctx}; if no container has this name any more, docker says so in the tab"
                )
            }
            AttachTarget::Kubernetes {
                context,
                namespace,
                pod,
                container,
                shell,
            } => {
                let c = match container {
                    Some(c) => format!("container {c}"),
                    None => "the pod's default container".into(),
                };
                let ctx = match context {
                    Some(c) => format!("kubectl context {c}"),
                    None => "kubectl context not recorded, so the current one applies".into(),
                };
                format!("kubectl pod {namespace}/{pod}, {c}, shell {shell}, {ctx}")
            }
        }
    }
}

/// How a docker context is shown: its name; `default (DOCKER_HOST)` when it is the default
/// context and `DOCKER_HOST` is set (then that variable, not the name, picks the daemon; its value
/// can hold a user and host and is never shown); `current context` when not known.
pub fn docker_context_label(context: Option<&str>, docker_host_set: bool) -> String {
    match context {
        Some("default") if docker_host_set => "default (DOCKER_HOST)".to_string(),
        Some(c) => sanitize_text(c, 48),
        None => "current context".to_string(),
    }
}

/// Whether `DOCKER_HOST` is set (non-empty) in NekoTerm's environment, which docker children
/// inherit. Only whether; the value is never read into anything shown.
pub fn docker_host_set() -> bool {
    std::env::var_os("DOCKER_HOST").is_some_and(|v| !v.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerError {
    InvalidIdentifier(String),
    InvalidShell(String),
}

impl std::fmt::Display for ContainerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContainerError::InvalidIdentifier(s) => write!(f, "invalid container identifier: {s}"),
            ContainerError::InvalidShell(s) => write!(f, "invalid shell path: {s}"),
        }
    }
}

impl std::error::Error for ContainerError {}

/// Sanitize untrusted display text from CLI output (strips control & bidi chars, caps length).
fn sanitize_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Strict identifier validation against option injection (`-` prefix) and unsafe characters.
pub fn validate_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/'))
}

/// A docker container name as docker makes them: `[a-zA-Z0-9][a-zA-Z0-9_.-]*`.
pub fn validate_docker_name(s: &str) -> bool {
    s.len() <= 253
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A docker context name as docker allows them: `[a-zA-Z0-9][a-zA-Z0-9_.+-]*`.
pub fn validate_docker_context(s: &str) -> bool {
    s.len() <= 128
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// A kubeconfig context name NekoTerm passes on: no leading `-`, no whitespace or control
/// characters, and only `[a-zA-Z0-9._:/@+-]` (EKS ARNs, GKE names, `user@cluster`).
pub fn validate_kube_context(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.starts_with('-')
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-')
        })
}

/// Strict validation for Kubernetes namespace, pod, and container names (`[a-zA-Z0-9._-]`).
/// Rejects `/` and `:` to prevent resource/type or subresource confusion in `kubectl exec`.
pub fn validate_k8s_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate a shell executable path for `exec` (e.g. `/bin/sh`, `/bin/bash`, `sh`).
pub fn validate_shell(shell: &str) -> bool {
    !shell.is_empty()
        && shell.len() <= 128
        && !shell.starts_with('-')
        && shell
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
}

fn bad_shell() -> ContainerError {
    ContainerError::InvalidShell("shell must be a safe path without spaces or leading '-'".into())
}

/// `["--context", ctx]` for a pinned docker context; nothing when it is not known.
fn docker_context_args(context: Option<&str>) -> Result<Vec<String>, ContainerError> {
    match context {
        None => Ok(Vec::new()),
        Some(c) if validate_docker_context(c) => Ok(vec!["--context".into(), c.to_string()]),
        Some(_) => Err(ContainerError::InvalidIdentifier(
            "docker context name is empty, starts with '-', or has disallowed characters".into(),
        )),
    }
}

/// `["--context", ctx]` for a pinned kubectl context; nothing when it is not known.
fn kube_context_args(context: Option<&str>) -> Result<Vec<String>, ContainerError> {
    match context {
        None => Ok(Vec::new()),
        Some(c) if validate_kube_context(c) => Ok(vec!["--context".into(), c.to_string()]),
        Some(_) => Err(ContainerError::InvalidIdentifier(
            "kubectl context name is empty, starts with '-', or has disallowed characters".into(),
        )),
    }
}

/// Build safe `docker` arguments (`["--context", ctx, "exec", "-it", name, shell]`).
pub fn build_docker_exec_args(
    context: Option<&str>,
    name: &str,
    shell: &str,
) -> Result<Vec<String>, ContainerError> {
    let mut args = docker_context_args(context)?;
    if !validate_docker_name(name) {
        return Err(ContainerError::InvalidIdentifier(
            "container name is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if !validate_shell(shell) {
        return Err(bad_shell());
    }
    args.extend([
        "exec".to_string(),
        "-it".to_string(),
        name.to_string(),
        shell.to_string(),
    ]);
    Ok(args)
}

/// Build safe `kubectl` arguments
/// (`["--context", ctx, "exec", "-it", "-n", ns, pod, "-c", c, "--", shell]`).
pub fn build_kubectl_exec_args(
    context: Option<&str>,
    namespace: &str,
    pod: &str,
    container: Option<&str>,
    shell: &str,
) -> Result<Vec<String>, ContainerError> {
    let mut args = kube_context_args(context)?;
    if !validate_k8s_identifier(namespace) {
        return Err(ContainerError::InvalidIdentifier(
            "namespace is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if !validate_k8s_identifier(pod) {
        return Err(ContainerError::InvalidIdentifier(
            "pod name is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if let Some(c) = container
        && !validate_k8s_identifier(c)
    {
        return Err(ContainerError::InvalidIdentifier(
            "container name is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if !validate_shell(shell) {
        return Err(bad_shell());
    }
    args.extend([
        "exec".to_string(),
        "-it".to_string(),
        "-n".to_string(),
        namespace.to_string(),
        pod.to_string(),
    ]);
    if let Some(c) = container {
        args.push("-c".into());
        args.push(c.to_string());
    }
    args.push("--".into());
    args.push(shell.to_string());
    Ok(args)
}

/// The `docker ps` arguments for a listing under `context` (validated before this is called).
pub fn docker_list_args(context: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = context
        .map(|c| vec!["--context".to_string(), c.to_string()])
        .unwrap_or_default();
    args.extend(["ps", "--format", DOCKER_FORMAT].map(String::from));
    args
}

/// The `kubectl get pods` arguments for a listing under `context` (validated before this is
/// called).
pub fn kubectl_list_args(context: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = context
        .map(|c| vec!["--context".to_string(), c.to_string()])
        .unwrap_or_default();
    args.extend(["get", "pods", "-A", "--no-headers", "-o", KUBECTL_COLUMNS].map(String::from));
    args
}

/// Build a [`SpawnSpec`] to attach an interactive shell inside a container using NekoTerm's local
/// PTY, and the tab title ([`AttachTarget::title`]).
pub fn attach_spawn_spec(
    target: &AttachTarget,
    cols: u16,
    rows: u16,
) -> Result<(SpawnSpec, String), ContainerError> {
    let (exec, args) = match target {
        AttachTarget::Docker {
            context,
            name,
            shell,
        } => (
            "docker",
            build_docker_exec_args(context.as_deref(), name, shell)?,
        ),
        AttachTarget::Kubernetes {
            context,
            namespace,
            pod,
            container,
            shell,
        } => (
            "kubectl",
            build_kubectl_exec_args(
                context.as_deref(),
                namespace,
                pod,
                container.as_deref(),
                shell,
            )?,
        ),
    };
    let mut base = SpawnSpec::default_shell(cols, rows);
    base.exec = exec.to_string();
    base.args = args;
    Ok((base, target.title()))
}

/// Parse output of `docker ps --format` with [`DOCKER_FORMAT`], listed under `context`.
pub fn parse_docker_ps(stdout: &str, context: Option<&str>) -> Vec<DockerContainer> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if out.len() >= PROBE_ITEMS {
            break;
        }
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut cols = line.splitn(5, '\t');
        let Some(id_raw) = cols.next() else { continue };
        let Some(name_raw) = cols.next() else {
            continue;
        };
        let image_raw = cols.next().unwrap_or("");
        let status_raw = cols.next().unwrap_or("");
        let state_raw = cols.next().unwrap_or("");
        let id = id_raw.trim();
        if !validate_identifier(id) {
            continue;
        }
        // Legacy links list several names ("web,other/alias"); the first is the container's own.
        // It is validated as printed: a name that fails (hidden characters, too long, an option)
        // refuses the row rather than being cleaned or cut into some other container's name.
        let raw_name = name_raw.split(',').next().unwrap_or("");
        let Some(name) = DockerName::parse(raw_name) else {
            continue;
        };
        out.push(DockerContainer {
            context: context.map(str::to_string),
            id: id.to_string(),
            display_name: sanitize_text(raw_name, 128),
            name,
            image: sanitize_text(image_raw, 128),
            status: sanitize_text(status_raw, 128),
            state: sanitize_text(state_raw, 32),
        });
    }
    out
}

/// Parse output of `kubectl get pods -A --no-headers -o` [`KUBECTL_COLUMNS`], listed under
/// `context`.
pub fn parse_kubectl_pods(stdout: &str, context: Option<&str>) -> Vec<KubePod> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if out.len() >= PROBE_ITEMS {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(ns_raw) = parts.next() else { continue };
        let Some(pod_raw) = parts.next() else {
            continue;
        };
        let status_raw = parts.next().unwrap_or("");
        let containers_raw = parts.next().unwrap_or("");
        if !validate_k8s_identifier(ns_raw) || !validate_k8s_identifier(pod_raw) {
            continue;
        }
        let containers: Vec<String> = containers_raw
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty() && *c != "<none>" && validate_k8s_identifier(c))
            .take(32)
            .map(|c| c.to_string())
            .collect();
        out.push(KubePod {
            context: context.map(str::to_string),
            namespace: ns_raw.to_string(),
            name: pod_raw.to_string(),
            status: sanitize_text(status_raw, 64),
            containers,
        });
    }
    out
}

/// The kubectl context a listing is pinned to, from `kubectl config current-context`. Three
/// outcomes: `Ok(Some(name))`; `Ok(None)`, kubectl reported that no current context is set (the
/// listing then runs without one and says so); `Err`, the check failed (timeout, error) or named
/// a context NekoTerm does not pass on, so nothing is listed under an unknown context.
fn pin_kube_context(outcome: RunOutcome) -> Result<Option<String>, ToolStatus> {
    match outcome {
        RunOutcome::Ok(out) => {
            let name = out.trim();
            if name.is_empty() {
                Ok(None)
            } else if validate_kube_context(name) {
                Ok(Some(name.to_string()))
            } else {
                Err(ToolStatus::Error(
                    "the current kubectl context name has characters NekoTerm does not pass on"
                        .into(),
                ))
            }
        }
        RunOutcome::NotFound => Err(ToolStatus::Unavailable),
        // kubectl's own way of saying that none is set (exit 1): "none", not a failure.
        RunOutcome::Failed(msg) if msg.contains("current-context is not set") => Ok(None),
        RunOutcome::Failed(msg) => Err(context_check_failed(&msg)),
    }
}

fn context_check_failed(msg: &str) -> ToolStatus {
    ToolStatus::Error(format!("could not read the current context: {msg}"))
}

/// The docker context a listing is pinned to, from `docker context show`: the same three
/// outcomes as [`pin_kube_context`] (empty output is "none reported").
fn pin_docker_context(outcome: RunOutcome) -> Result<Option<String>, ToolStatus> {
    match outcome {
        RunOutcome::Ok(out) => {
            let name = out.trim();
            if name.is_empty() {
                Ok(None)
            } else if validate_docker_context(name) {
                Ok(Some(name.to_string()))
            } else {
                Err(ToolStatus::Error(
                    "the current docker context name has characters NekoTerm does not pass on"
                        .into(),
                ))
            }
        }
        RunOutcome::NotFound => Err(ToolStatus::Unavailable),
        // A failed check (timeout, error, a docker without contexts): nothing is listed.
        RunOutcome::Failed(msg) => Err(context_check_failed(&msg)),
    }
}

enum RunOutcome {
    Ok(String),
    NotFound,
    Failed(String),
}

fn run_bounded_cmd(program: &str, args: &[&str]) -> RunOutcome {
    run_bounded_cmd_with_timeout(program, args, DISCOVERY_TIMEOUT)
}

/// The `Command` for one discovery probe: no shell, no stdin, piped stdout and stderr, no console
/// window on Windows, and no NekoTerm secrets in its environment.
fn discovery_command(program: &str, args: &[&str]) -> Command {
    let mut cmd = crate::platform::child_command(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_bounded_cmd_with_timeout(program: &str, args: &[&str], timeout: Duration) -> RunOutcome {
    let mut cmd = discovery_command(program, args);

    let mut child = {
        let _guard = crate::platform::spawn_lock();
        match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RunOutcome::NotFound,
            Err(e) => return RunOutcome::Failed(e.to_string()),
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return RunOutcome::Failed("missing stdout pipe".into());
    };
    let stderr = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = stdout.take(MAX_STDOUT_BYTES as u64 + 1);
        let _ = limited.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let mut chunk = [0u8; 1024];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let rem = 4096usize.saturating_sub(buf.len());
                        if rem > 0 {
                            buf.extend_from_slice(&chunk[..n.min(rem)]);
                        }
                    }
                }
            }
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("command timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(e.to_string());
            }
        }
    };

    let st = match status {
        Err(why) => {
            // Do not join pipe reader threads on timeout/error: a grandchild may still hold stdio
            // open and joining would block indefinitely.
            return RunOutcome::Failed(why);
        }
        Ok(st) => st,
    };

    let out_bytes = stdout_handle.join().unwrap_or_default();
    let err_bytes = stderr_handle.join().unwrap_or_default();

    if !st.success() {
        let err_msg = sanitize_text(&String::from_utf8_lossy(&err_bytes), 200);
        if err_msg.is_empty() {
            RunOutcome::Failed(format!("exited with {st}"))
        } else {
            RunOutcome::Failed(err_msg)
        }
    } else if out_bytes.len() > MAX_STDOUT_BYTES {
        RunOutcome::Failed("output exceeded 1 MiB limit".into())
    } else {
        RunOutcome::Ok(String::from_utf8_lossy(&out_bytes).into_owned())
    }
}

/// The bounded runner, as the discovery pipeline takes it (tests give a fake).
fn run_real(program: &str, args: &[String]) -> RunOutcome {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_bounded_cmd(program, &args)
}

/// Discover Docker containers locally, under the docker context current now (captured first and
/// passed explicitly, so the list and every attach from it name the same context).
pub fn discover_docker() -> (ToolStatus, Option<String>, Vec<DockerContainer>, bool) {
    discover_docker_with(&mut run_real)
}

/// The docker probe, list and parse, with the runner given: context check, then the listing with
/// that context, then each item carries it.
fn discover_docker_with(
    run: &mut dyn FnMut(&str, &[String]) -> RunOutcome,
) -> (ToolStatus, Option<String>, Vec<DockerContainer>, bool) {
    let probe = run("docker", &["context".to_string(), "show".to_string()]);
    let context = match pin_docker_context(probe) {
        Ok(c) => c,
        Err(status) => return (status, None, Vec::new(), false),
    };
    match run("docker", &docker_list_args(context.as_deref())) {
        RunOutcome::Ok(out) => {
            let mut list = parse_docker_ps(&out, context.as_deref());
            let cut = cap_list(&mut list);
            (ToolStatus::Ok, context, list, cut)
        }
        RunOutcome::NotFound => (ToolStatus::Unavailable, None, Vec::new(), false),
        RunOutcome::Failed(msg) => (ToolStatus::Error(msg), context, Vec::new(), false),
    }
}

/// Discover Kubernetes pods across all namespaces, under the kubectl context current now
/// (captured first and passed explicitly, like [`discover_docker`]).
pub fn discover_kubectl() -> (ToolStatus, Option<String>, Vec<KubePod>, bool) {
    discover_kubectl_with(&mut run_real)
}

/// The kubectl probe, list and parse, with the runner given.
fn discover_kubectl_with(
    run: &mut dyn FnMut(&str, &[String]) -> RunOutcome,
) -> (ToolStatus, Option<String>, Vec<KubePod>, bool) {
    let probe = run(
        "kubectl",
        &["config".to_string(), "current-context".to_string()],
    );
    let context = match pin_kube_context(probe) {
        Ok(c) => c,
        Err(status) => return (status, None, Vec::new(), false),
    };
    match run("kubectl", &kubectl_list_args(context.as_deref())) {
        RunOutcome::Ok(out) => {
            let mut pods = parse_kubectl_pods(&out, context.as_deref());
            let cut = cap_list(&mut pods);
            (ToolStatus::Ok, context, pods, cut)
        }
        RunOutcome::NotFound => (ToolStatus::Unavailable, None, Vec::new(), false),
        RunOutcome::Failed(msg) => (ToolStatus::Error(msg), context, Vec::new(), false),
    }
}

/// Discover both Docker containers and Kubernetes pods in parallel.
pub fn discover_all() -> DiscoveryResult {
    std::thread::scope(|s| {
        let docker_job = s.spawn(discover_docker);
        let kube_job = s.spawn(discover_kubectl);
        let (docker_status, docker_context, docker, docker_cut) =
            docker_job.join().unwrap_or_else(|_| {
                (
                    ToolStatus::Error("docker discovery panicked".into()),
                    None,
                    Vec::new(),
                    false,
                )
            });
        let (kube_status, kube_context, kube, kube_cut) = kube_job.join().unwrap_or_else(|_| {
            (
                ToolStatus::Error("kubectl discovery panicked".into()),
                None,
                Vec::new(),
                false,
            )
        });
        DiscoveryResult {
            docker_status,
            docker_context,
            docker_host_set: docker_host_set(),
            docker,
            docker_cut,
            kube_status,
            kube_context,
            kube,
            kube_cut,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_probes_do_not_inherit_the_ai_api_key() {
        let cmd = discovery_command("docker", &["ps"]);
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == crate::spec::AI_API_KEY_ENV && v.is_none()),
            "a container probe must not inherit the AI API key"
        );
    }

    #[test]
    fn parses_docker_ps_and_sanitizes_untrusted_fields() {
        let out = "abc123def456\tweb-app\tnginx:1.25\tUp 2 hours\n\
                   -evilflag\tbad\timg\tUp\n\
                   999888777666\tdb\x1b[31m\u{202e}prod\tpostgres:16\tUp 5 minutes\n";
        let list = parse_docker_ps(out, None);
        // The option-like id and the name with escape and bidi characters are refused.
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "abc123def456");
        assert_eq!(list[0].name.as_str(), "web-app");
        assert_eq!(list[0].display_name, "web-app");
        assert_eq!(list[0].image, "nginx:1.25");
        assert_eq!(list[0].status, "Up 2 hours");
    }

    #[test]
    fn a_list_longer_than_the_cap_says_it_was_cut() {
        let row = |i: usize| format!("abc{i:06}\tweb{i}\timg\tUp\trunning\n");
        let fits: String = (0..512).map(row).collect();
        let over: String = (0..600).map(row).collect();
        let calls = std::cell::Cell::new(0);
        let mut run = |_: &str, a: &[String]| {
            calls.set(calls.get() + 1);
            if a.first().map(String::as_str) == Some("context") {
                RunOutcome::Ok("default\n".into())
            } else if calls.get() < 3 {
                RunOutcome::Ok(fits.clone())
            } else {
                RunOutcome::Ok(over.clone())
            }
        };
        let (_, _, items, cut) = discover_docker_with(&mut run);
        assert_eq!(items.len(), 512);
        assert!(!cut, "exactly 512 is not a cut list");
        let (_, _, items, cut) = discover_docker_with(&mut run);
        assert_eq!(items.len(), 512);
        assert!(cut, "600 rows listed as 512 must say so");
    }

    #[test]
    fn parses_kubectl_pods_and_rejects_bad_names() {
        let out = "default       api-7f9c   Running   api,sidecar\n\
                   -kube-system  bad-pod  Running   c\n\
                   prod          worker-1 Pending   <none>\n";
        let pods = parse_kubectl_pods(out, None);
        assert_eq!(pods.len(), 2);
        assert_eq!(pods[0].namespace, "default");
        assert_eq!(pods[0].name, "api-7f9c");
        assert_eq!(pods[0].status, "Running");
        assert_eq!(pods[0].containers, vec!["api", "sidecar"]);
        assert_eq!(pods[1].namespace, "prod");
        assert!(pods[1].containers.is_empty());
    }

    #[test]
    fn argv_builders_refuse_option_injection_and_bad_shells() {
        assert_eq!(
            build_docker_exec_args(None, "abc123", "/bin/sh").unwrap(),
            vec!["exec", "-it", "abc123", "/bin/sh"]
        );
        assert!(matches!(
            build_docker_exec_args(None, "--privileged", "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_docker_exec_args(None, "-it", "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_docker_exec_args(None, "abc 123", "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_docker_exec_args(None, "abc123", "-sh"),
            Err(ContainerError::InvalidShell(_))
        ));
        assert!(matches!(
            build_docker_exec_args(None, "abc123", "/bin/sh;id"),
            Err(ContainerError::InvalidShell(_))
        ));

        assert_eq!(
            build_kubectl_exec_args(None, "default", "api-0", Some("app"), "/bin/sh").unwrap(),
            vec![
                "exec", "-it", "-n", "default", "api-0", "-c", "app", "--", "/bin/sh"
            ]
        );
        assert_eq!(
            build_kubectl_exec_args(None, "default", "api-0", None, "/bin/sh").unwrap(),
            vec!["exec", "-it", "-n", "default", "api-0", "--", "/bin/sh"]
        );
        assert!(matches!(
            build_kubectl_exec_args(None, "-all", "api-0", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args(None, "default", "--help", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args(None, "default", "api-0", Some("-bad"), "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
    }

    #[test]
    fn attach_spawn_spec_builds_direct_exec_without_shell() {
        let (spec, title) = attach_spawn_spec(
            &AttachTarget::Docker {
                context: Some("desktop-linux".into()),
                name: "my-app".into(),
                shell: "/bin/sh".into(),
            },
            80,
            24,
        )
        .unwrap();
        assert_eq!(spec.exec, "docker");
        assert_eq!(
            spec.args,
            vec![
                "--context",
                "desktop-linux",
                "exec",
                "-it",
                "my-app",
                "/bin/sh"
            ]
        );
        assert_eq!(title, "docker: my-app @ desktop-linux");
    }

    #[test]
    fn k8s_identifiers_reject_slash_and_colon() {
        assert!(validate_k8s_identifier("default"));
        assert!(validate_k8s_identifier("api-pod.v1_0"));
        assert!(!validate_k8s_identifier("pod/other"));
        assert!(!validate_k8s_identifier("pod:8080"));
        assert!(matches!(
            build_kubectl_exec_args(None, "ns/bad", "pod", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args(None, "default", "pods/other", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args(None, "default", "pod", Some("c:1"), "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
    }

    // --- G4 (implicit-state audit 2, item 19): the attach target is one explicit value. ---

    fn pod(phase: &str, containers: &[&str]) -> KubePod {
        KubePod {
            context: Some("prod-cluster".into()),
            namespace: "shop".into(),
            name: "api-0".into(),
            status: phase.into(),
            containers: containers.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn g4a_the_list_and_the_attach_name_the_same_kube_context() {
        // The listing runs under the context captured for it...
        assert_eq!(
            kubectl_list_args(Some("prod-cluster")),
            vec![
                "--context",
                "prod-cluster",
                "get",
                "pods",
                "-A",
                "--no-headers",
                "-o",
                KUBECTL_COLUMNS,
            ]
        );
        // ...the parsed pods carry it...
        let pods = parse_kubectl_pods("shop api-0 Running app\n", Some("prod-cluster"));
        assert_eq!(pods[0].context.as_deref(), Some("prod-cluster"));
        // ...and the attach passes it explicitly, with the namespace.
        let t = pods[0].attach_choices(DEFAULT_SHELL).expect("running")[0].clone();
        let (spec, title) = attach_spawn_spec(&t, 80, 24).expect("valid");
        assert_eq!(spec.exec, "kubectl");
        assert_eq!(
            spec.args,
            vec![
                "--context",
                "prod-cluster",
                "exec",
                "-it",
                "-n",
                "shop",
                "api-0",
                "-c",
                "app",
                "--",
                "/bin/sh"
            ]
        );
        // The title shows where it attached.
        assert!(
            title.contains("prod-cluster") && title.contains("shop/api-0"),
            "{title}"
        );
    }

    #[test]
    fn g4a_docker_context_is_pinned_too() {
        assert_eq!(
            docker_list_args(Some("remote-box")),
            vec!["--context", "remote-box", "ps", "--format", DOCKER_FORMAT]
        );
        let list = parse_docker_ps(
            "3f2a9c1b\tweb\tnginx\tUp 2 hours\trunning\n",
            Some("remote-box"),
        );
        let t = list[0].attach_target(DEFAULT_SHELL).expect("running");
        let (spec, title) = attach_spawn_spec(&t, 80, 24).expect("valid");
        assert_eq!(
            spec.args,
            vec!["--context", "remote-box", "exec", "-it", "web", "/bin/sh"]
        );
        assert!(title.contains("remote-box"), "{title}");
    }

    #[test]
    fn g4a_an_unknown_context_is_said_not_guessed() {
        // A target saved before contexts were recorded: no --context, and it says so.
        let t = AttachTarget::Kubernetes {
            context: None,
            namespace: "shop".into(),
            pod: "api-0".into(),
            container: None,
            shell: "/bin/sh".into(),
        };
        let (spec, title) = attach_spawn_spec(&t, 80, 24).expect("valid");
        assert_eq!(spec.args[0], "exec");
        assert!(title.contains("current context"), "{title}");
        assert!(t.describe().contains("not recorded"), "{}", t.describe());
        let d = AttachTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        assert!(d.describe().contains("not recorded"), "{}", d.describe());
    }

    #[test]
    fn g4a_context_and_new_arguments_refuse_option_injection() {
        for bad in ["--kubeconfig=/tmp/x", "-n", "a b", "a\nb", ""] {
            assert!(!validate_kube_context(bad), "{bad:?}");
            assert!(!validate_docker_context(bad), "{bad:?}");
            assert!(matches!(
                build_kubectl_exec_args(Some(bad), "ns", "pod", Some("c"), "/bin/sh"),
                Err(ContainerError::InvalidIdentifier(_))
            ));
            assert!(matches!(
                build_docker_exec_args(Some(bad), "web", "/bin/sh"),
                Err(ContainerError::InvalidIdentifier(_))
            ));
        }
        // Real context names pass: EKS ARNs, GKE names, user@cluster.
        for good in [
            "arn:aws:eks:eu-west-1:123456789012:cluster/prod",
            "gke_project_europe-west1_prod",
            "admin@kind-dev",
        ] {
            assert!(validate_kube_context(good), "{good}");
        }
        assert!(validate_docker_context("desktop-linux"));
        assert!(!validate_docker_context("ctx/x"));
        // A current context whose name NekoTerm would not pass on is a listing error, not an
        // unpinned listing.
        assert!(matches!(
            pin_kube_context(RunOutcome::Ok("--kubeconfig=/x\n".into())),
            Err(ToolStatus::Error(_))
        ));
        assert_eq!(
            pin_kube_context(RunOutcome::Ok("prod\n".into())),
            Ok(Some("prod".into()))
        );
        // A failed check is not "no context" (review finding 3).
        assert!(matches!(
            pin_kube_context(RunOutcome::Failed("no context".into())),
            Err(ToolStatus::Error(_))
        ));
    }

    #[test]
    fn g4b_a_pod_with_several_containers_offers_each_and_passes_c() {
        let p = pod("Running", &["api", "sidecar"]);
        let choices = p.attach_choices(DEFAULT_SHELL).expect("running");
        assert_eq!(choices.len(), 2);
        let args: Vec<Vec<String>> = choices
            .iter()
            .map(|t| attach_spawn_spec(t, 80, 24).expect("valid").0.args)
            .collect();
        assert!(args[0].windows(2).any(|w| w == ["-c", "api"]));
        assert!(args[1].windows(2).any(|w| w == ["-c", "sidecar"]));
        // The chosen container is in the target and the title.
        let (_, title) = attach_spawn_spec(&choices[1], 80, 24).expect("valid");
        assert!(title.contains("sidecar"), "{title}");
    }

    #[test]
    fn g4c_only_running_pods_and_containers_are_attachable() {
        for phase in ["Pending", "Succeeded", "Failed", "Unknown", ""] {
            let why = pod(phase, &["app"])
                .attach_choices(DEFAULT_SHELL)
                .expect_err(phase);
            assert!(why.contains("running"), "{why}");
        }
        let why = pod("Running", &[])
            .attach_choices(DEFAULT_SHELL)
            .expect_err("none");
        assert!(why.contains("container"), "{why}");
        for (state, ok) in [
            ("running", true),
            ("paused", false),
            ("restarting", false),
            ("exited", false),
            ("", false),
        ] {
            let c = &parse_docker_ps(&format!("abc123\tweb\timg\tUp\t{state}\n"), None)[0];
            assert_eq!(c.state, state);
            let r = c.attach_target(DEFAULT_SHELL);
            assert_eq!(r.is_ok(), ok, "{state}: {r:?}");
            if let Err(why) = r {
                assert!(why.contains("running"), "{why}");
            }
        }
    }

    #[test]
    fn g4d_docker_attaches_by_name_not_short_id() {
        let c = &parse_docker_ps("3f2a9c1b\tweb\tnginx\tUp\trunning\n", None)[0];
        let t = c.attach_target(DEFAULT_SHELL).expect("running");
        assert_eq!(
            t,
            AttachTarget::Docker {
                context: None,
                name: "web".into(),
                shell: "/bin/sh".into()
            }
        );
        let (spec, _) = attach_spawn_spec(&t, 80, 24).expect("valid");
        assert_eq!(spec.args, vec!["exec", "-it", "web", "/bin/sh"]);
        assert!(!spec.args.iter().any(|a| a.contains("3f2a9c")));
        // A name docker could not have made, or a legacy "a,b" list: the first name is used,
        // and a name that does not pass is not attachable (it is never replaced by the id).
        let c = &parse_docker_ps("abc123\tweb,old/link\timg\tUp\trunning\n", None)[0];
        assert_eq!(
            c.attach_target(DEFAULT_SHELL).map(|t| t.title()),
            Ok("docker: web".to_string() + " @ current context")
        );
        assert!(parse_docker_ps("abc123\t-evil\timg\tUp\trunning\n", None).is_empty());
        // The text says what happens when the name is gone.
        assert!(
            t.describe().contains("no container has this name"),
            "{}",
            t.describe()
        );
    }

    // --- Item 19 review findings. ---

    #[test]
    fn r1_a_long_docker_name_is_attached_whole_not_cut() {
        let long = "a".repeat(200);
        let list = parse_docker_ps(&format!("abc123\t{long}\timg\tUp\trunning\n"), None);
        let t = list[0].attach_target(DEFAULT_SHELL).expect("running");
        assert!(
            matches!(&t, AttachTarget::Docker { name, .. } if *name == long),
            "{t:?}"
        );
    }

    #[test]
    fn r1_a_name_with_hidden_characters_is_refused_not_cleaned_into_another() {
        for hidden in ["we\u{200b}b", "w\u{202e}eb", "web\u{7}", "web name"] {
            let list = parse_docker_ps(
                &format!("abc123\t{hidden}\timg\tUp\trunning\nfff999\tweb\timg\tUp\trunning\n"),
                None,
            );
            // Only the real "web" row is left; the hidden one never becomes a second "web".
            assert_eq!(list.len(), 1, "{hidden:?}: {list:?}");
            assert_eq!(list[0].id, "fff999");
        }
    }

    #[test]
    fn r3_a_failed_context_check_is_a_listing_error_not_an_unpinned_list() {
        for pin in [pin_kube_context, pin_docker_context] {
            match pin(RunOutcome::Failed("command timed out".into())) {
                Err(ToolStatus::Error(m)) => {
                    assert!(m.contains("could not read the current context"), "{m}");
                    assert!(m.contains("timed out"), "{m}");
                }
                other => panic!("a failed check must not list: {other:?}"),
            }
            // A name, and "none reported" (empty output), stay distinct from a failure.
            assert_eq!(
                pin(RunOutcome::Ok("ctx1\n".into())),
                Ok(Some("ctx1".into()))
            );
            assert_eq!(pin(RunOutcome::Ok("\n".into())), Ok(None));
        }
        // kubectl's way of reporting that no current context is set is "none", not a failure.
        assert_eq!(
            pin_kube_context(RunOutcome::Failed(
                "error: current-context is not set".into()
            )),
            Ok(None)
        );
        assert!(matches!(
            pin_docker_context(RunOutcome::Ok("bad/name\n".into())),
            Err(ToolStatus::Error(_))
        ));
    }

    #[test]
    fn r2_a_default_docker_context_under_docker_host_says_so_without_its_value() {
        assert_eq!(
            docker_context_label(Some("default"), true),
            "default (DOCKER_HOST)"
        );
        assert_eq!(docker_context_label(Some("default"), false), "default");
        assert_eq!(docker_context_label(Some("remote-box"), true), "remote-box");
        assert_eq!(docker_context_label(None, true), "current context");
        let d = AttachTarget::Docker {
            context: Some("default".into()),
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        assert_eq!(d.title_with(true), "docker: web @ default (DOCKER_HOST)");
        assert_eq!(d.title_with(false), "docker: web @ default");
        let k = AttachTarget::Kubernetes {
            context: Some("default".into()),
            namespace: "ns".into(),
            pod: "p".into(),
            container: None,
            shell: "/bin/sh".into(),
        };
        assert!(!k.title_with(true).contains("DOCKER_HOST"));
    }

    #[test]
    fn r4_the_log_host_is_written_from_the_whole_target() {
        let k = AttachTarget::Kubernetes {
            context: Some("arn:aws:eks:eu-west-1:1:cluster/prod".into()),
            namespace: "shop".into(),
            pod: "api-0".into(),
            container: Some("sidecar".into()),
            shell: "/bin/sh".into(),
        };
        assert_eq!(
            k.log_host(),
            "k8s:shop/api-0/sidecar@arn:aws:eks:eu-west-1:1:cluster/prod"
        );
        let d = AttachTarget::Docker {
            context: Some("desktop-linux".into()),
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        assert_eq!(d.log_host(), "docker:web@desktop-linux");
        let old = AttachTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        assert_eq!(old.log_host(), "docker:web");
    }

    /// A fake bounded runner: answers the context check with `probe` and the listing with
    /// `list`, and records every command.
    fn fake<'a>(
        probe: RunOutcome,
        list: &'static str,
        calls: &'a mut Vec<(String, Vec<String>)>,
    ) -> impl FnMut(&str, &[String]) -> RunOutcome + 'a {
        let mut probe = Some(probe);
        move |prog, args| {
            calls.push((prog.to_string(), args.to_vec()));
            if calls.len() == 1 {
                probe.take().unwrap_or(RunOutcome::NotFound)
            } else {
                RunOutcome::Ok(list.to_string())
            }
        }
    }

    #[test]
    fn r5_the_captured_docker_context_is_the_one_listed_and_attached() {
        let mut calls = Vec::new();
        let (status, ctx, items, _) = discover_docker_with(&mut fake(
            RunOutcome::Ok("ctx-a\n".into()),
            "abc\tweb\timg\tUp\trunning\ndef\tdb\timg\tUp\trunning\n",
            &mut calls,
        ));
        assert_eq!(status, ToolStatus::Ok);
        assert_eq!(ctx.as_deref(), Some("ctx-a"));
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            ("docker".into(), vec!["context".into(), "show".into()])
        );
        assert_eq!(calls[1].0, "docker");
        assert_eq!(calls[1].1, docker_list_args(Some("ctx-a")));
        assert_eq!(items.len(), 2);
        for c in &items {
            let t = c.attach_target(DEFAULT_SHELL).expect("running");
            assert_eq!(t.context(), Some("ctx-a"));
        }
        // A bad name or a failed check: an error, and nothing is listed.
        for probe in [
            RunOutcome::Ok("bad/name\n".into()),
            RunOutcome::Failed("timed out".into()),
        ] {
            let mut calls = Vec::new();
            let (status, _, items, _) = discover_docker_with(&mut fake(probe, "x", &mut calls));
            assert!(matches!(status, ToolStatus::Error(_)), "{status:?}");
            assert!(items.is_empty());
            assert_eq!(calls.len(), 1, "no listing after a refused context");
        }
    }

    #[test]
    fn r5_the_captured_kube_context_is_the_one_listed_and_attached() {
        let mut calls = Vec::new();
        let (status, ctx, pods, _) = discover_kubectl_with(&mut fake(
            RunOutcome::Ok("prod@eks\n".into()),
            "shop api-0 Running api,sidecar\nshop api-1 Running api\n",
            &mut calls,
        ));
        assert_eq!(status, ToolStatus::Ok);
        assert_eq!(ctx.as_deref(), Some("prod@eks"));
        assert_eq!(
            calls[0],
            (
                "kubectl".into(),
                vec!["config".into(), "current-context".into()]
            )
        );
        assert_eq!(calls[1].1, kubectl_list_args(Some("prod@eks")));
        let targets: Vec<AttachTarget> = pods
            .iter()
            .flat_map(|p| p.attach_choices(DEFAULT_SHELL).expect("running"))
            .collect();
        assert_eq!(targets.len(), 3);
        for t in &targets {
            assert_eq!(t.context(), Some("prod@eks"));
            let (spec, _) = attach_spawn_spec(t, 80, 24).expect("valid");
            assert_eq!(spec.args[..2], ["--context", "prod@eks"]);
        }
        // No current context set: listed without one, and said so (ctx None).
        let mut calls = Vec::new();
        let (status, ctx, _, _) = discover_kubectl_with(&mut fake(
            RunOutcome::Failed("error: current-context is not set".into()),
            "",
            &mut calls,
        ));
        assert_eq!((status, ctx), (ToolStatus::Ok, None));
        assert_eq!(calls[1].1, kubectl_list_args(None));
        // A failed check: an error, nothing listed.
        let mut calls = Vec::new();
        let (status, _, _, _) = discover_kubectl_with(&mut fake(
            RunOutcome::Failed("command timed out".into()),
            "",
            &mut calls,
        ));
        assert!(
            matches!(status, ToolStatus::Error(ref m) if m.contains("could not read the current context"))
        );
        assert_eq!(calls.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_returns_without_hanging_on_grandchild_pipes_and_stderr_drains_cleanly() {
        let start = Instant::now();
        let out = run_bounded_cmd_with_timeout(
            "sh",
            &["-c", "sleep 2 & sleep 2"],
            Duration::from_millis(120),
        );
        assert!(matches!(out, RunOutcome::Failed(ref m) if m.contains("timed out")));
        // Wait should not block on the 2-second background sleep.
        assert!(start.elapsed() < Duration::from_millis(1500));

        // Large stderr (> 4 KiB) is drained to EOF without SIGPIPE and capped in memory.
        let big_err = run_bounded_cmd_with_timeout(
            "sh",
            &["-c", "head -c 16384 /dev/zero | tr '\\0' 'x' >&2; exit 2"],
            Duration::from_secs(2),
        );
        match big_err {
            RunOutcome::Failed(msg) => assert!(!msg.is_empty()),
            _ => panic!("expected failure"),
        }
    }
}
