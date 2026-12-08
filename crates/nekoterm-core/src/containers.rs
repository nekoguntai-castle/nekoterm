//! Local Docker & Kubernetes container discovery and safe `exec` argv builders.
//!
//! Discovery invokes `docker` and `kubectl` directly via `Command::new` (never a shell), enforces
//! a 4s wall-clock timeout and a 1 MiB stdout cap, and gracefully reports `Unavailable` when a
//! tool is not installed. Identifiers are strictly validated against option injection (`-` prefix)
//! and control/whitespace characters before building `exec` arguments.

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

/// A running Docker container discovered locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerContainer {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
}

/// A running Kubernetes pod (and its containers) discovered via `kubectl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KubePod {
    pub namespace: String,
    pub name: String,
    pub status: String,
    pub containers: Vec<String>,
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
    pub docker: Vec<DockerContainer>,
    pub kube_status: ToolStatus,
    pub kube: Vec<KubePod>,
}

/// Target for attaching a shell inside a local PTY tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachTarget {
    Docker {
        id: String,
        name: String,
        shell: String,
    },
    Kubernetes {
        namespace: String,
        pod: String,
        container: Option<String>,
        shell: String,
    },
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

/// Build safe `docker exec` arguments (`["exec", "-it", id, shell]`).
pub fn build_docker_exec_args(id: &str, shell: &str) -> Result<Vec<String>, ContainerError> {
    if !validate_identifier(id) {
        return Err(ContainerError::InvalidIdentifier(
            "container ID/name is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if !validate_shell(shell) {
        return Err(ContainerError::InvalidShell(
            "shell must be a safe path without spaces or leading '-'".into(),
        ));
    }
    Ok(vec![
        "exec".into(),
        "-it".into(),
        id.to_string(),
        shell.to_string(),
    ])
}

/// Build safe `kubectl exec` arguments (`["exec", "-it", "-n", ns, pod, ..., "--", shell]`).
pub fn build_kubectl_exec_args(
    namespace: &str,
    pod: &str,
    container: Option<&str>,
    shell: &str,
) -> Result<Vec<String>, ContainerError> {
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
        return Err(ContainerError::InvalidShell(
            "shell must be a safe path without spaces or leading '-'".into(),
        ));
    }
    let mut args = vec![
        "exec".into(),
        "-it".into(),
        "-n".into(),
        namespace.to_string(),
        pod.to_string(),
    ];
    if let Some(c) = container {
        args.push("-c".into());
        args.push(c.to_string());
    }
    args.push("--".into());
    args.push(shell.to_string());
    Ok(args)
}

/// Build a [`SpawnSpec`] to attach an interactive shell inside a container using NekoTerm's local PTY.
pub fn attach_spawn_spec(
    target: &AttachTarget,
    cols: u16,
    rows: u16,
) -> Result<(SpawnSpec, String), ContainerError> {
    let (exec, args, title) = match target {
        AttachTarget::Docker { id, name, shell } => {
            let args = build_docker_exec_args(id, shell)?;
            let display_name = sanitize_text(if name.is_empty() { id } else { name }, 64);
            (
                "docker".to_string(),
                args,
                format!("docker: {display_name}"),
            )
        }
        AttachTarget::Kubernetes {
            namespace,
            pod,
            container,
            shell,
        } => {
            let args = build_kubectl_exec_args(namespace, pod, container.as_deref(), shell)?;
            let display_pod = sanitize_text(pod, 64);
            let display_ns = sanitize_text(namespace, 32);
            (
                "kubectl".to_string(),
                args,
                format!("k8s: {display_ns}/{display_pod}"),
            )
        }
    };
    let mut base = SpawnSpec::default_shell(cols, rows);
    base.exec = exec;
    base.args = args;
    Ok((base, title))
}

/// Parse output of `docker ps --format '{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}'`.
pub fn parse_docker_ps(stdout: &str) -> Vec<DockerContainer> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if out.len() >= MAX_ITEMS {
            break;
        }
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut cols = line.splitn(4, '\t');
        let Some(id_raw) = cols.next() else { continue };
        let Some(name_raw) = cols.next() else {
            continue;
        };
        let image_raw = cols.next().unwrap_or("");
        let status_raw = cols.next().unwrap_or("");
        let id = id_raw.trim();
        if !validate_identifier(id) {
            continue;
        }
        out.push(DockerContainer {
            id: id.to_string(),
            name: sanitize_text(name_raw, 128),
            image: sanitize_text(image_raw, 128),
            status: sanitize_text(status_raw, 128),
        });
    }
    out
}

/// Parse output of `kubectl get pods -A --no-headers -o custom-columns=NAMESPACE:.metadata.namespace,NAME:.metadata.name,STATUS:.status.phase,CONTAINERS:.spec.containers[*].name`.
pub fn parse_kubectl_pods(stdout: &str) -> Vec<KubePod> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if out.len() >= MAX_ITEMS {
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
            namespace: ns_raw.to_string(),
            name: pod_raw.to_string(),
            status: sanitize_text(status_raw, 64),
            containers,
        });
    }
    out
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

/// Discover running Docker containers locally.
pub fn discover_docker() -> (ToolStatus, Vec<DockerContainer>) {
    match run_bounded_cmd(
        "docker",
        &[
            "ps",
            "--format",
            "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}",
        ],
    ) {
        RunOutcome::Ok(out) => (ToolStatus::Ok, parse_docker_ps(&out)),
        RunOutcome::NotFound => (ToolStatus::Unavailable, Vec::new()),
        RunOutcome::Failed(msg) => (ToolStatus::Error(msg), Vec::new()),
    }
}

/// Discover Kubernetes pods across all namespaces locally.
pub fn discover_kubectl() -> (ToolStatus, Vec<KubePod>) {
    match run_bounded_cmd(
        "kubectl",
        &[
            "get",
            "pods",
            "-A",
            "--no-headers",
            "-o",
            "custom-columns=NAMESPACE:.metadata.namespace,NAME:.metadata.name,STATUS:.status.phase,CONTAINERS:.spec.containers[*].name",
        ],
    ) {
        RunOutcome::Ok(out) => (ToolStatus::Ok, parse_kubectl_pods(&out)),
        RunOutcome::NotFound => (ToolStatus::Unavailable, Vec::new()),
        RunOutcome::Failed(msg) => (ToolStatus::Error(msg), Vec::new()),
    }
}

/// Discover both Docker containers and Kubernetes pods in parallel.
pub fn discover_all() -> DiscoveryResult {
    std::thread::scope(|s| {
        let docker_job = s.spawn(discover_docker);
        let kube_job = s.spawn(discover_kubectl);
        let (docker_status, docker) = docker_job.join().unwrap_or_else(|_| {
            (
                ToolStatus::Error("docker discovery panicked".into()),
                Vec::new(),
            )
        });
        let (kube_status, kube) = kube_job.join().unwrap_or_else(|_| {
            (
                ToolStatus::Error("kubectl discovery panicked".into()),
                Vec::new(),
            )
        });
        DiscoveryResult {
            docker_status,
            docker,
            kube_status,
            kube,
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
        let list = parse_docker_ps(out);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "abc123def456");
        assert_eq!(list[0].name, "web-app");
        assert_eq!(list[0].image, "nginx:1.25");
        assert_eq!(list[0].status, "Up 2 hours");
        assert_eq!(list[1].id, "999888777666");
        assert_eq!(list[1].name, "db[31mprod");
    }

    #[test]
    fn parses_kubectl_pods_and_rejects_bad_names() {
        let out = "default       api-7f9c   Running   api,sidecar\n\
                   -kube-system  bad-pod  Running   c\n\
                   prod          worker-1 Pending   <none>\n";
        let pods = parse_kubectl_pods(out);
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
            build_docker_exec_args("abc123", "/bin/sh").unwrap(),
            vec!["exec", "-it", "abc123", "/bin/sh"]
        );
        assert!(matches!(
            build_docker_exec_args("--privileged", "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_docker_exec_args("-it", "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_docker_exec_args("abc 123", "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_docker_exec_args("abc123", "-sh"),
            Err(ContainerError::InvalidShell(_))
        ));
        assert!(matches!(
            build_docker_exec_args("abc123", "/bin/sh;id"),
            Err(ContainerError::InvalidShell(_))
        ));

        assert_eq!(
            build_kubectl_exec_args("default", "api-0", Some("app"), "/bin/sh").unwrap(),
            vec![
                "exec", "-it", "-n", "default", "api-0", "-c", "app", "--", "/bin/sh"
            ]
        );
        assert_eq!(
            build_kubectl_exec_args("default", "api-0", None, "/bin/sh").unwrap(),
            vec!["exec", "-it", "-n", "default", "api-0", "--", "/bin/sh"]
        );
        assert!(matches!(
            build_kubectl_exec_args("-all", "api-0", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args("default", "--help", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args("default", "api-0", Some("-bad"), "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
    }

    #[test]
    fn attach_spawn_spec_builds_direct_exec_without_shell() {
        let (spec, title) = attach_spawn_spec(
            &AttachTarget::Docker {
                id: "c1".into(),
                name: "my-app".into(),
                shell: "/bin/sh".into(),
            },
            80,
            24,
        )
        .unwrap();
        assert_eq!(spec.exec, "docker");
        assert_eq!(spec.args, vec!["exec", "-it", "c1", "/bin/sh"]);
        assert_eq!(title, "docker: my-app");
    }

    #[test]
    fn k8s_identifiers_reject_slash_and_colon() {
        assert!(validate_k8s_identifier("default"));
        assert!(validate_k8s_identifier("api-pod.v1_0"));
        assert!(!validate_k8s_identifier("pod/other"));
        assert!(!validate_k8s_identifier("pod:8080"));
        assert!(matches!(
            build_kubectl_exec_args("ns/bad", "pod", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args("default", "pods/other", None, "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            build_kubectl_exec_args("default", "pod", Some("c:1"), "/bin/sh"),
            Err(ContainerError::InvalidIdentifier(_))
        ));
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
