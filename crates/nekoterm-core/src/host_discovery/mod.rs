//! Dynamic host discovery across Tailscale, opt-in AWS EC2/SSM, and local VMs
//! (WSL, Multipass, Lima).
//!
//! All external CLI invocations go directly through [`Command::new`] (never a shell),
//! serialize process creation via [`crate::platform::spawn_lock`], enforce wall-clock
//! timeouts, cap stdout at 2 MiB and stderr at 4 KiB, and never block joining pipe
//! reader threads after a timeout or grandchild pipe leak. All CLI output is treated as
//! untrusted: identifiers are allow-list validated against option injection and shell
//! metacharacters, and display strings are stripped of ANSI escapes, control characters,
//! and Unicode bidi/zero-width overrides.

pub mod ansible;
pub mod aws;
pub mod azure;
pub mod gcp;
pub mod http;
pub mod local_vm;
pub mod netbox;
pub mod proxmox;
pub mod tailscale;
pub mod yaml_subset;

use crate::SpawnSpec;
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// Wall-clock timeout for local discovery commands (Tailscale, WSL, Multipass, Lima).
pub const LOCAL_TIMEOUT: Duration = Duration::from_secs(4);
/// Wall-clock timeout for cloud API discovery commands (AWS EC2 / SSM, GCP, Azure, Proxmox, NetBox).
pub const CLOUD_TIMEOUT: Duration = Duration::from_secs(10);
/// Alias kept for existing AWS callers.
pub const AWS_TIMEOUT: Duration = CLOUD_TIMEOUT;
/// Maximum stdout bytes accepted from a single discovery command (2 MiB).
pub const MAX_STDOUT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum stderr bytes retained in memory for diagnostics (4 KiB).
pub const MAX_STDERR_BYTES: usize = 4 * 1024;
/// Maximum discovered hosts kept per source to bound UI and memory usage.
pub const MAX_ITEMS: usize = crate::containers::MAX_ITEMS;
pub use crate::containers::{PROBE_ITEMS, cap_list, cut_notice};
/// Maximum tags kept per discovered host.
pub const MAX_TAGS_PER_HOST: usize = 16;

/// Discovery provider category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HostSource {
    Tailscale,
    AwsEc2,
    AwsSsm,
    Gcp,
    Azure,
    Ansible,
    Proxmox,
    NetBox,
    LocalVm,
}

impl HostSource {
    /// Human-readable source label.
    pub fn label(self) -> &'static str {
        match self {
            HostSource::Tailscale => "Tailscale",
            HostSource::AwsEc2 => "AWS EC2",
            HostSource::AwsSsm => "AWS SSM",
            HostSource::Gcp => "GCP",
            HostSource::Azure => "Azure",
            HostSource::Ansible => "Ansible",
            HostSource::Proxmox => "Proxmox VE",
            HostSource::NetBox => "NetBox",
            HostSource::LocalVm => "Local VMs",
        }
    }

    /// All sources in deterministic display order.
    pub const ALL: [HostSource; 9] = [
        HostSource::Tailscale,
        HostSource::AwsEc2,
        HostSource::AwsSsm,
        HostSource::Gcp,
        HostSource::Azure,
        HostSource::Ansible,
        HostSource::Proxmox,
        HostSource::NetBox,
        HostSource::LocalVm,
    ];
}

/// Outcome of querying a single discovery source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceStatus {
    Ok,
    /// Some providers of the source answered and at least one failed: the listing is what the
    /// others returned, and the text names the failures.
    Partial(String),
    Disabled,
    Unavailable(String),
    Error(String),
}

/// How NekoTerm opens a terminal session to a discovered host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostConnect {
    Ssh {
        host: String,
        port: u16,
        user: Option<String>,
    },
    LocalPty {
        program: String,
        args: Vec<String>,
    },
}

/// What runs on the far side of a discovered host, where that changes how its shell is driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostPlatform {
    /// A POSIX shell (also the answer when the source does not say).
    #[default]
    Unix,
    /// A Windows host: a PowerShell session.
    Windows,
}

/// A sanitized host discovered from a local or cloud source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub source: HostSource,
    pub id: String,
    pub name: String,
    pub address: String,
    pub detail: String,
    pub tags: Vec<String>,
    pub online: bool,
    pub platform: HostPlatform,
    pub connect: HostConnect,
}

/// Machine-local host discovery configuration.
///
/// All cloud, inventory, and API providers are strictly opt-in (`false` by default) so NekoTerm
/// never makes cloud/network API calls or triggers credential/SSO prompts without explicit consent.
/// API tokens are runtime-only [`Zeroizing<String>`] values leased fresh from the vault/keychain
/// and redacted in [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq)]
pub struct DiscoveryConfig {
    pub tailscale: bool,
    pub local_vms: bool,
    pub aws_ec2: bool,
    pub aws_ssm: bool,
    pub aws_profile: Option<String>,
    pub aws_region: Option<String>,
    pub gcp: bool,
    pub gcp_project: Option<String>,
    pub gcp_zone: Option<String>,
    pub azure: bool,
    pub azure_subscription: Option<String>,
    pub azure_resource_group: Option<String>,
    pub ansible: bool,
    pub ansible_paths: Vec<PathBuf>,
    pub proxmox: bool,
    pub proxmox_url: Option<String>,
    pub proxmox_token: Option<Zeroizing<String>>,
    pub netbox: bool,
    pub netbox_url: Option<String>,
    pub netbox_token: Option<Zeroizing<String>>,
}

impl fmt::Debug for DiscoveryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryConfig")
            .field("tailscale", &self.tailscale)
            .field("local_vms", &self.local_vms)
            .field("aws_ec2", &self.aws_ec2)
            .field("aws_ssm", &self.aws_ssm)
            .field("aws_profile", &self.aws_profile)
            .field("aws_region", &self.aws_region)
            .field("gcp", &self.gcp)
            .field("gcp_project", &self.gcp_project)
            .field("gcp_zone", &self.gcp_zone)
            .field("azure", &self.azure)
            .field("azure_subscription", &self.azure_subscription)
            .field("azure_resource_group", &self.azure_resource_group)
            .field("ansible", &self.ansible)
            .field("ansible_paths", &self.ansible_paths)
            .field("proxmox", &self.proxmox)
            .field("proxmox_url", &self.proxmox_url)
            .field(
                "proxmox_token",
                &self.proxmox_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("netbox", &self.netbox)
            .field("netbox_url", &self.netbox_url)
            .field(
                "netbox_token",
                &self.netbox_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            tailscale: true,
            local_vms: true,
            aws_ec2: false,
            aws_ssm: false,
            aws_profile: None,
            aws_region: None,
            gcp: false,
            gcp_project: None,
            gcp_zone: None,
            azure: false,
            azure_subscription: None,
            azure_resource_group: None,
            ansible: false,
            ansible_paths: Vec::new(),
            proxmox: false,
            proxmox_url: None,
            proxmox_token: None,
            netbox: false,
            netbox_url: None,
            netbox_token: None,
        }
    }
}

/// Combined snapshot returned by [`discover_all`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverySnapshot {
    pub statuses: Vec<(HostSource, SourceStatus)>,
    pub hosts: Vec<DiscoveredHost>,
    /// Sources whose listing was cut at [`MAX_ITEMS`] (more exist than `hosts` holds).
    pub cut: Vec<HostSource>,
    /// The AWS context this snapshot's EC2 / SSM listings ran in (`None` when neither AWS
    /// source was enabled or the context could not be resolved). SSM hosts carry it in their
    /// `start-session` arguments.
    pub aws: Option<aws::AwsContext>,
}

impl DiscoverySnapshot {
    /// Look up the recorded status for `source`.
    pub fn status_of(&self, source: HostSource) -> Option<&SourceStatus> {
        self.statuses
            .iter()
            .find(|(s, _)| *s == source)
            .map(|(_, st)| st)
    }
}

/// Errors produced when validating or building a local PTY spawn specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryError {
    UnsupportedConnectKind,
    InvalidProgram(String),
    InvalidArg(String),
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiscoveryError::UnsupportedConnectKind => {
                write!(f, "discovered host uses SSH, not a local PTY command")
            }
            DiscoveryError::InvalidProgram(msg) => {
                write!(f, "disallowed discovery command: {msg}")
            }
            DiscoveryError::InvalidArg(msg) => {
                write!(f, "invalid discovery command argument: {msg}")
            }
        }
    }
}

impl std::error::Error for DiscoveryError {}

/// Strip ANSI escape sequences (CSI/OSC/two-byte ESC), control characters, and
/// Unicode bidi/zero-width overrides from untrusted CLI output, and cap length.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut chars = raw.chars().peekable();
    let mut count = 0usize;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI: ESC [ params intermediate final (0x40..=0x7E)
                    let _ = chars.next();
                    for ch in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&ch) {
                            break;
                        }
                    }
                    continue;
                }
                Some(']') => {
                    // OSC: ESC ] ... BEL or ST (ESC \)
                    let _ = chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek().copied() == Some('\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                    continue;
                }
                Some(next) if ('\x40'..='\x5f').contains(&next) => {
                    let _ = chars.next();
                    continue;
                }
                _ => continue,
            }
        }
        if c.is_control()
            || matches!(
                c,
                '\u{00ad}'
                    | '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
        {
            continue;
        }
        if count >= max_chars {
            break;
        }
        out.push(c);
        count += 1;
    }

    out.trim().to_string()
}

/// Validate a hostname or IP address for SSH connections.
///
/// Rejects empty strings, leading `-` (option injection), whitespace, quotes,
/// control characters, IPv6 zone suffixes (`%`), and shell metacharacters.
pub fn validate_host_or_ip(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 || s.starts_with('-') {
        return false;
    }
    if s.parse::<IpAddr>().is_ok() {
        return true;
    }
    if s.starts_with('.') || s.ends_with('.') || s.contains("..") {
        return false;
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return false;
    }
    s.split('.')
        .all(|label| !label.is_empty() && label.len() <= 63 && !label.starts_with('-'))
}

/// Validate an AWS CLI profile or region name (`^[A-Za-z0-9._-]{1,64}$`, no leading `-`).
pub fn validate_aws_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate an AWS CLI `--profile` / `--region` value passed as its own argument (never through a
/// shell): 1–128 characters, no leading `-`, no whitespace or control characters. Looser than
/// [`validate_aws_name`] because real profile names use `@`, `/`, `:` and can be long.
pub fn validate_aws_cli_value(s: &str) -> bool {
    !s.is_empty()
        && s.chars().count() <= 128
        && !s.starts_with('-')
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Validate an AWS EC2 / SSM managed instance identifier (`^(i|mi)-[0-9a-f]{8,32}$`).
pub fn validate_aws_instance_id(s: &str) -> bool {
    let Some(hex) = s.strip_prefix("i-").or_else(|| s.strip_prefix("mi-")) else {
        return false;
    };
    (8..=32).contains(&hex.len())
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate a local VM or WSL distribution name against option injection, whitespace,
/// quotes, control characters, and shell metacharacters.
pub fn validate_vm_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate an optional SSH username against option injection and metacharacters.
pub fn validate_username(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate a `HostConnect::LocalPty` and construct a [`SpawnSpec`] and tab title
/// without shell interpolation.
///
/// Only the four structured discovery commands (`aws ssm start-session`, `wsl.exe -d`,
/// `multipass shell`, `limactl shell`) with allow-listed argument shapes are accepted.
pub fn local_spawn_spec(
    connect: &HostConnect,
    cols: u16,
    rows: u16,
) -> Result<(SpawnSpec, String), DiscoveryError> {
    let HostConnect::LocalPty { program, args } = connect else {
        return Err(DiscoveryError::UnsupportedConnectKind);
    };

    let title = match program.as_str() {
        "aws" => {
            let target = validate_ssm_args(args)?;
            format!("ssm: {target}")
        }
        "wsl.exe" => {
            let name = validate_wsl_args(args)?;
            format!("wsl: {name}")
        }
        "multipass" => {
            let name = validate_shell_vm_args("multipass", args)?;
            format!("multipass: {name}")
        }
        "limactl" => {
            let name = validate_shell_vm_args("limactl", args)?;
            format!("lima: {name}")
        }
        _ => {
            return Err(DiscoveryError::InvalidProgram(
                "program is not an allowed discovery helper".into(),
            ));
        }
    };

    let mut base = SpawnSpec::default_shell(cols, rows);
    base.exec = program.clone();
    base.args = args.clone();
    Ok((base, title))
}

fn validate_wsl_args(args: &[String]) -> Result<&str, DiscoveryError> {
    let expected = || DiscoveryError::InvalidArg("expected `wsl.exe -d <distro> --cd ~`".into());
    let Some(name) = args.get(1).map(String::as_str) else {
        return Err(expected());
    };
    if args != crate::shell::wsl_args(name) {
        return Err(expected());
    }
    if !validate_vm_name(name) {
        return Err(DiscoveryError::InvalidArg(
            "invalid WSL distribution name".into(),
        ));
    }
    Ok(name)
}

fn validate_shell_vm_args<'a>(tool: &str, args: &'a [String]) -> Result<&'a str, DiscoveryError> {
    if args.len() != 2 || args[0] != "shell" {
        return Err(DiscoveryError::InvalidArg(format!(
            "expected `{tool} shell <vm>`"
        )));
    }
    let name = args[1].as_str();
    if !validate_vm_name(name) {
        return Err(DiscoveryError::InvalidArg(format!(
            "invalid {tool} instance name"
        )));
    }
    Ok(name)
}

fn validate_ssm_args(args: &[String]) -> Result<&str, DiscoveryError> {
    if args.len() < 4 || args[0] != "ssm" || args[1] != "start-session" || args[2] != "--target" {
        return Err(DiscoveryError::InvalidArg(
            "expected `aws ssm start-session --target <instance-id>`".into(),
        ));
    }
    let target = args[3].as_str();
    if !validate_aws_instance_id(target) {
        return Err(DiscoveryError::InvalidArg(
            "invalid AWS SSM instance ID".into(),
        ));
    }
    let mut i = 4usize;
    let mut seen_profile = false;
    let mut seen_region = false;
    while i < args.len() {
        let Some(flag) = args.get(i).map(String::as_str) else {
            break;
        };
        let Some(val) = args.get(i + 1).map(String::as_str) else {
            return Err(DiscoveryError::InvalidArg(
                "missing value for AWS option".into(),
            ));
        };
        match flag {
            "--profile" if !seen_profile && validate_aws_cli_value(val) => {
                seen_profile = true;
            }
            "--region" if !seen_region && validate_aws_cli_value(val) => {
                seen_region = true;
            }
            _ => {
                return Err(DiscoveryError::InvalidArg(
                    "disallowed or invalid AWS option".into(),
                ));
            }
        }
        i += 2;
    }
    Ok(target)
}

pub(crate) enum RunOutcome {
    Ok(Vec<u8>),
    NotFound,
    Failed(String),
}

pub(crate) fn classify_cmd_result(
    success: bool,
    status_text: &str,
    out_bytes: Vec<u8>,
    err_bytes: &[u8],
) -> RunOutcome {
    if out_bytes.len() > MAX_STDOUT_BYTES {
        RunOutcome::Failed("output exceeded 2 MiB limit".into())
    } else if !success {
        let err_msg = sanitize_text(&String::from_utf8_lossy(err_bytes), 200);
        if err_msg.is_empty() {
            RunOutcome::Failed(format!("exited with {status_text}"))
        } else {
            RunOutcome::Failed(err_msg)
        }
    } else {
        RunOutcome::Ok(out_bytes)
    }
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

/// Run a discovery subprocess directly without a shell, enforcing `timeout`,
/// a 2 MiB stdout cap, a 4 KiB stderr cap, and no blocking `.join()` on timeout.
pub(crate) fn run_bounded_cmd(program: &str, args: &[&str], timeout: Duration) -> RunOutcome {
    let mut cmd = discovery_command(program, args);

    let mut child = {
        let _guard = crate::platform::spawn_lock();
        match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RunOutcome::NotFound,
            Err(e) => return RunOutcome::Failed(sanitize_text(&e.to_string(), 200)),
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return RunOutcome::Failed("missing stdout pipe".into());
    };
    let stderr = child.stderr.take();

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();

    if std::thread::Builder::new()
        .name("host-disc-stdout".into())
        .stack_size(crate::IO_THREAD_STACK)
        .spawn(move || {
            let mut buf = Vec::new();
            let mut limited = stdout.take(MAX_STDOUT_BYTES as u64 + 1);
            let _ = limited.read_to_end(&mut buf);
            let _ = out_tx.send(buf);
        })
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return RunOutcome::Failed("failed to start stdout reader".into());
    }

    if std::thread::Builder::new()
        .name("host-disc-stderr".into())
        .stack_size(crate::IO_THREAD_STACK)
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr {
                let mut chunk = [0u8; 1024];
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let rem = MAX_STDERR_BYTES.saturating_sub(buf.len());
                            if rem > 0 {
                                buf.extend_from_slice(&chunk[..n.min(rem)]);
                            }
                        }
                    }
                }
            }
            let _ = err_tx.send(buf);
        })
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return RunOutcome::Failed("failed to start stderr reader".into());
    }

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
                break Err(sanitize_text(&e.to_string(), 200));
            }
        }
    };

    let st = match status {
        Err(why) => {
            // Do not join pipe reader threads on timeout/error: a grandchild may still hold
            // stdio open and joining would block indefinitely.
            return RunOutcome::Failed(why);
        }
        Ok(st) => st,
    };

    let rem = deadline.saturating_duration_since(Instant::now());
    let Ok(out_bytes) = out_rx.recv_timeout(rem) else {
        // Grandchild kept stdout open past deadline: abandon reader thread safely.
        return RunOutcome::Failed("command timed out".into());
    };

    if out_bytes.len() > MAX_STDOUT_BYTES {
        return RunOutcome::Failed("output exceeded 2 MiB limit".into());
    }

    let err_bytes = if !st.success() {
        let err_rem = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        err_rx.recv_timeout(err_rem).unwrap_or_default()
    } else {
        Vec::new()
    };

    classify_cmd_result(st.success(), &st.to_string(), out_bytes, &err_bytes)
}

/// Sort discovered hosts deterministically (online first, then case-insensitive name, then id).
pub(crate) fn sort_hosts(hosts: &mut [DiscoveredHost]) {
    hosts.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Run all enabled discovery sources concurrently in bounded threads.
///
/// Disabled sources immediately return [`SourceStatus::Disabled`] without spawning
/// any thread or subprocess.
pub fn discover_all(config: &DiscoveryConfig) -> DiscoverySnapshot {
    // Resolve the AWS context once, so both listings (and every host built from them) use the
    // same profile and region.
    let aws_ctx = (config.aws_ec2 || config.aws_ssm).then(|| aws::aws_context_for(config));
    let run_aws = |run: fn(&aws::AwsContext) -> (SourceStatus, Vec<DiscoveredHost>)| match &aws_ctx
    {
        Some(Ok(ctx)) => run(ctx),
        Some(Err(msg)) => (SourceStatus::Error(msg.clone()), Vec::new()),
        None => (SourceStatus::Disabled, Vec::new()),
    };
    std::thread::scope(|s| {
        let ts_job = config.tailscale.then(|| s.spawn(tailscale::discover));
        let ec2_job = config
            .aws_ec2
            .then(|| s.spawn(|| run_aws(aws::discover_ec2_in)));
        let ssm_job = config
            .aws_ssm
            .then(|| s.spawn(|| run_aws(aws::discover_ssm_in)));
        let gcp_job = config.gcp.then(|| s.spawn(|| gcp::discover(config)));
        let azure_job = config.azure.then(|| s.spawn(|| azure::discover(config)));
        let ansible_job = config
            .ansible
            .then(|| s.spawn(|| ansible::discover(config)));
        let proxmox_job = config
            .proxmox
            .then(|| s.spawn(|| proxmox::discover(config)));
        let netbox_job = config.netbox.then(|| s.spawn(|| netbox::discover(config)));
        let vm_job = config.local_vms.then(|| s.spawn(local_vm::discover));

        let mut statuses = Vec::with_capacity(HostSource::ALL.len());
        let mut hosts = Vec::new();
        let mut cut = Vec::new();

        let mut collect = |source: HostSource,
                           job: Option<
            std::thread::ScopedJoinHandle<'_, (SourceStatus, Vec<DiscoveredHost>)>,
        >| {
            match job {
                None => statuses.push((source, SourceStatus::Disabled)),
                Some(handle) => match handle.join() {
                    Ok((st, mut list)) => {
                        if cap_list(&mut list) {
                            cut.push(source);
                        }
                        statuses.push((source, st));
                        hosts.extend(list);
                    }
                    Err(_) => statuses.push((
                        source,
                        SourceStatus::Error(format!("{} discovery panicked", source.label())),
                    )),
                },
            }
        };

        collect(HostSource::Tailscale, ts_job);
        collect(HostSource::AwsEc2, ec2_job);
        collect(HostSource::AwsSsm, ssm_job);
        collect(HostSource::Gcp, gcp_job);
        collect(HostSource::Azure, azure_job);
        collect(HostSource::Ansible, ansible_job);
        collect(HostSource::Proxmox, proxmox_job);
        collect(HostSource::NetBox, netbox_job);
        collect(HostSource::LocalVm, vm_job);

        DiscoverySnapshot {
            statuses,
            hosts,
            cut,
            aws: aws_ctx.clone().and_then(Result::ok),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_list_is_reported_and_an_exact_fit_is_not() {
        let mut fits: Vec<usize> = (0..MAX_ITEMS).collect();
        assert!(!cap_list(&mut fits));
        assert_eq!(fits.len(), MAX_ITEMS);
        assert_eq!(cut_notice(false), None);
        let mut over: Vec<usize> = (0..PROBE_ITEMS + 40).collect();
        assert!(cap_list(&mut over));
        assert_eq!(over.len(), MAX_ITEMS);
        assert!(
            cut_notice(true)
                .expect("a notice")
                .contains("First 512 shown")
        );
    }

    #[test]
    fn discovery_probes_do_not_inherit_the_ai_api_key() {
        let cmd = discovery_command("aws", &["ec2", "describe-instances"]);
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == crate::spec::AI_API_KEY_ENV && v.is_none()),
            "a discovery probe must not inherit the AI API key"
        );
    }

    #[test]
    fn sanitize_text_strips_ansi_bidi_zero_width_and_control_chars() {
        let raw = "  web\x1b[31m-prod\x1b[0m\u{202e}evil\u{200b}\u{feff}\x1b]0;title\x07\r\n\t ";
        assert_eq!(sanitize_text(raw, 64), "web-prodevil");
        assert_eq!(sanitize_text("abcdef", 4), "abcd");
        assert_eq!(sanitize_text("clean-host.local", 64), "clean-host.local");
    }

    #[test]
    fn validators_reject_option_injection_whitespace_quotes_and_metacharacters() {
        assert!(validate_host_or_ip("100.64.0.1"));
        assert!(validate_host_or_ip("fd7a:115c:a1e0::1"));
        assert!(validate_host_or_ip("web-01.tail1234.ts.net"));
        assert!(!validate_host_or_ip(""));
        assert!(!validate_host_or_ip("-oProxyCommand=evil"));
        assert!(!validate_host_or_ip("--help"));
        assert!(!validate_host_or_ip("host name"));
        assert!(!validate_host_or_ip("host;id"));
        assert!(!validate_host_or_ip("host'quote"));
        assert!(!validate_host_or_ip("host\"quote"));
        assert!(!validate_host_or_ip("host`cmd`"));
        assert!(!validate_host_or_ip("fe80::1%eth0"));
        assert!(!validate_host_or_ip(".leading.dot"));
        assert!(!validate_host_or_ip("trailing.dot."));
        assert!(!validate_host_or_ip("a..b"));

        assert!(validate_aws_name("prod-admin_1.0"));
        assert!(validate_aws_name("us-west-2"));
        assert!(!validate_aws_name(""));
        assert!(!validate_aws_name("-profile"));
        assert!(!validate_aws_name("bad profile"));
        assert!(!validate_aws_name("us-east-1;id"));
        assert!(!validate_aws_name(&"a".repeat(65)));

        assert!(validate_aws_instance_id("i-0123456789abcdef0"));
        assert!(validate_aws_instance_id("mi-01234567"));
        assert!(!validate_aws_instance_id("i-1234567"));
        assert!(!validate_aws_instance_id("i-0123456789ABCDEF"));
        assert!(!validate_aws_instance_id("-i-01234567"));
        assert!(!validate_aws_instance_id("ec2-01234567"));
        assert!(!validate_aws_instance_id("i-01234567;id"));

        assert!(validate_vm_name("Ubuntu-24.04"));
        assert!(validate_vm_name("dev_box"));
        assert!(!validate_vm_name(""));
        assert!(!validate_vm_name("-d"));
        assert!(!validate_vm_name("my vm"));
        assert!(!validate_vm_name("vm\"quote"));
        assert!(!validate_vm_name("vm;rm"));
    }

    #[test]
    fn local_spawn_spec_validates_structured_commands_and_rejects_ssh_or_injection() {
        let ssh = HostConnect::Ssh {
            host: "100.64.0.1".into(),
            port: 22,
            user: None,
        };
        assert!(matches!(
            local_spawn_spec(&ssh, 80, 24),
            Err(DiscoveryError::UnsupportedConnectKind)
        ));

        let (spec, title) = local_spawn_spec(
            &HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: crate::shell::wsl_args("Ubuntu-24.04"),
            },
            100,
            30,
        )
        .unwrap();
        assert_eq!(spec.exec, "wsl.exe");
        assert_eq!(spec.args, vec!["-d", "Ubuntu-24.04", "--cd", "~"]);
        assert_eq!(spec.cols, 100);
        assert_eq!(spec.rows, 30);
        assert_eq!(title, "wsl: Ubuntu-24.04");

        let (spec, title) = local_spawn_spec(
            &HostConnect::LocalPty {
                program: "aws".into(),
                args: vec![
                    "ssm".into(),
                    "start-session".into(),
                    "--target".into(),
                    "i-0123456789abcdef0".into(),
                    "--profile".into(),
                    "prod".into(),
                    "--region".into(),
                    "ap-northeast-1".into(),
                ],
            },
            80,
            24,
        )
        .unwrap();
        assert_eq!(spec.exec, "aws");
        assert_eq!(title, "ssm: i-0123456789abcdef0");

        // Reject arbitrary programs and injected arguments.
        assert!(matches!(
            local_spawn_spec(
                &HostConnect::LocalPty {
                    program: "sh".into(),
                    args: vec!["-c".into(), "id".into()],
                },
                80,
                24
            ),
            Err(DiscoveryError::InvalidProgram(_))
        ));
        assert!(matches!(
            local_spawn_spec(
                &HostConnect::LocalPty {
                    program: "wsl.exe".into(),
                    args: vec!["-d".into(), "-evil".into()],
                },
                80,
                24
            ),
            Err(DiscoveryError::InvalidArg(_))
        ));
        assert!(matches!(
            local_spawn_spec(
                &HostConnect::LocalPty {
                    program: "aws".into(),
                    args: vec![
                        "ssm".into(),
                        "start-session".into(),
                        "--target".into(),
                        "i-01234567".into(),
                        "--endpoint-url".into(),
                        "http://evil".into(),
                    ],
                },
                80,
                24
            ),
            Err(DiscoveryError::InvalidArg(_))
        ));
    }

    #[test]
    fn discover_all_disabled_sources_return_disabled_without_spawning() {
        let cfg = DiscoveryConfig {
            tailscale: false,
            local_vms: false,
            ..DiscoveryConfig::default()
        };
        let start = Instant::now();
        let snap = discover_all(&cfg);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(snap.hosts.is_empty());
        for src in HostSource::ALL {
            assert_eq!(snap.status_of(src), Some(&SourceStatus::Disabled));
        }
    }

    #[test]
    fn default_config_keeps_cloud_and_inventory_strictly_opt_in_and_debug_redacts_tokens() {
        let mut cfg = DiscoveryConfig::default();
        assert!(cfg.tailscale);
        assert!(cfg.local_vms);
        assert!(!cfg.aws_ec2);
        assert!(!cfg.aws_ssm);
        assert!(!cfg.gcp);
        assert!(!cfg.azure);
        assert!(!cfg.ansible);
        assert!(!cfg.proxmox);
        assert!(!cfg.netbox);

        cfg.proxmox_token = Some(Zeroizing::new("root@pam!t=SUPERSECRET_PVE".into()));
        cfg.netbox_token = Some(Zeroizing::new("nbt_SUPERSECRET_NB".into()));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("SUPERSECRET_PVE"), "{dbg}");
        assert!(!dbg.contains("SUPERSECRET_NB"), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
    }

    #[test]
    fn http_mock_proxmox_and_netbox_enforce_auth_same_origin_and_no_redirects() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let server = std::thread::spawn(move || {
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");

                let (status, body) = if path == "/api2/json/cluster/resources" {
                    assert!(
                        req.to_ascii_lowercase()
                            .contains("authorization: pveapitoken=root@pam!tok=pvesecret")
                    );
                    (
                        "200 OK",
                        r#"{"data":[{"type":"node","node":"pve1","status":"online"},{"type":"qemu","vmid":101,"name":"vm1.local","node":"pve1","status":"running","tags":"lab;app"}]}"#,
                    )
                } else if path == "/api2/json/cluster/status" {
                    (
                        "200 OK",
                        r#"{"data":[{"type":"node","name":"pve1","ip":"10.0.0.10","online":1}]}"#,
                    )
                } else if path.starts_with("/api/dcim/devices/") {
                    assert!(
                        req.to_ascii_lowercase()
                            .contains("authorization: bearer nbt_nbsecret")
                    );
                    // Malicious cross-origin `next` link must be rejected!
                    (
                        "200 OK",
                        r#"{"results":[{"id":1,"name":"sw1","primary_ip":{"address":"10.1.0.1/24"},"status":{"value":"active","label":"Active"}}],"next":"https://evil.example.com/steal"}"#,
                    )
                } else if path.starts_with("/api/virtualization/virtual-machines/") {
                    (
                        "200 OK",
                        r#"{"results":[{"id":2,"name":"vm2","primary_ip":{"address":"10.1.0.2/24"},"status":{"value":"active","label":"Active"}}],"next":null}"#,
                    )
                } else {
                    ("302 Found", "")
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let pve_cfg = DiscoveryConfig {
            tailscale: false,
            local_vms: false,
            proxmox: true,
            proxmox_url: Some(base_url.clone()),
            proxmox_token: Some(Zeroizing::new("root@pam!tok=pvesecret".into())),
            ..DiscoveryConfig::default()
        };
        let (st, pve_hosts) = proxmox::discover(&pve_cfg);
        assert_eq!(st, SourceStatus::Ok);
        assert_eq!(pve_hosts.len(), 2);

        let nb_cfg = DiscoveryConfig {
            tailscale: false,
            local_vms: false,
            netbox: true,
            netbox_url: Some(base_url),
            netbox_token: Some(Zeroizing::new("nbt_nbsecret".into())),
            ..DiscoveryConfig::default()
        };
        let (nb_st, nb_hosts) = netbox::discover(&nb_cfg);
        // Devices failed on cross-origin pagination; VMs succeeded -> Partial with cross-origin refusal.
        match nb_st {
            SourceStatus::Partial(msg) => {
                assert!(msg.contains("different origin"), "{msg}");
                assert!(!msg.contains("nbt_nbsecret"), "{msg}");
            }
            other => panic!("expected Partial with cross-origin error, got {other:?}"),
        }
        assert!(nb_hosts.iter().any(|h| h.name == "vm2"));
        drop(server);
    }

    #[test]
    fn oversize_stdout_beats_nonzero_exit_such_as_sigpipe() {
        let huge = vec![b'x'; MAX_STDOUT_BYTES + 1];
        let outcome = classify_cmd_result(false, "signal: 13 (SIGPIPE)", huge, b"Broken pipe");
        assert!(
            matches!(outcome, RunOutcome::Failed(ref m) if m.contains("2 MiB")),
            "oversized stdout must report the 2 MiB limit even when child exits with SIGPIPE"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_runner_handles_timeout_grandchild_pipe_and_oversized_stdout() {
        let start = Instant::now();
        let out = run_bounded_cmd(
            "sh",
            &["-c", "sleep 2 & sleep 2"],
            Duration::from_millis(120),
        );
        assert!(matches!(out, RunOutcome::Failed(ref m) if m.contains("timed out")));
        assert!(start.elapsed() < Duration::from_millis(1500));

        // Child exits quickly while a grandchild holds stdout open.
        let start = Instant::now();
        let out = run_bounded_cmd(
            "sh",
            &["-c", "sleep 2 & echo hi"],
            Duration::from_millis(150),
        );
        assert!(matches!(out, RunOutcome::Failed(ref m) if m.contains("timed out")));
        assert!(start.elapsed() < Duration::from_millis(1500));

        // Output exceeding 2 MiB (large enough to trigger SIGPIPE after reader stops at 2 MiB + 1)
        // is reported cleanly as exceeding the 2 MiB limit.
        let oversized = run_bounded_cmd(
            "sh",
            &["-c", "head -c 2500000 /dev/zero"],
            Duration::from_secs(4),
        );
        assert!(matches!(oversized, RunOutcome::Failed(ref m) if m.contains("2 MiB")));
    }
}
