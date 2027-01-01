//! Managed `kubectl port-forward` lifecycle (UI-free).
//!
//! Security & lifecycle invariants:
//! * Strictly binds to loopback (`--address 127.0.0.1`) — never `0.0.0.0`.
//! * Always targets `pod/<name>` after strict `validate_k8s_identifier` checks (no `/`, `:`, or
//!   leading `-`), preventing resource-type confusion and option injection.
//! * Hard cap [`MAX_ACTIVE_PORT_FORWARDS`] (32) active forwards; refuses duplicate explicit local
//!   ports among active/starting forwards.
//! * Every child process is spawned via [`crate::platform::child_command`] under
//!   [`crate::platform::spawn_lock`], placed in its own process group (`setpgid`) on Unix and a
//!   `KILL_ON_JOB_CLOSE` job object on Windows so teardown and app exit never leak orphaned
//!   `kubectl` processes.
//! * Ephemeral runtime state only — never persisted to disk.

use super::{ContainerError, kube_context_args, sanitize_text, validate_k8s_identifier};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Maximum concurrently active/starting `kubectl port-forward` processes.
pub const MAX_ACTIVE_PORT_FORWARDS: usize = 32;
/// Maximum stderr bytes kept for failure diagnostics (4 KiB).
const MAX_STDERR_BYTES: usize = 4 * 1024;
/// Maximum single stdout line bytes read from `kubectl port-forward` (4 KiB).
const MAX_STDOUT_LINE_BYTES: usize = 4 * 1024;

/// Monotonic identifier for a managed port-forward entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PortForwardId(pub u64);

/// Bind address policy for `kubectl port-forward`.
///
/// Strictly localhost-only (`127.0.0.1`) for least-privilege safety.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PortForwardBind {
    #[default]
    Localhost,
}

impl PortForwardBind {
    pub fn as_str(self) -> &'static str {
        match self {
            PortForwardBind::Localhost => "127.0.0.1",
        }
    }
}

/// Validated specification for a `kubectl port-forward` tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardSpec {
    pub context: Option<String>,
    pub namespace: String,
    pub pod: String,
    /// `0` asks `kubectl` / the OS to assign an ephemeral localhost port.
    pub local_port: u16,
    /// Target port inside the pod (`1..=65535`; `0` is rejected).
    pub remote_port: u16,
    pub bind_address: PortForwardBind,
}

impl PortForwardSpec {
    /// Human-readable target label (`<ns>/<pod>:<remote>`).
    pub fn target_label(&self) -> String {
        format!(
            "{}/{}:{}",
            sanitize_text(&self.namespace, 32),
            sanitize_text(&self.pod, 64),
            self.remote_port
        )
    }
}

/// Runtime state of a managed port forward.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortForwardState {
    Starting,
    Active { bound_local_port: u16 },
    Failed(String),
    Stopped,
}

impl PortForwardState {
    pub fn is_live(&self) -> bool {
        matches!(
            self,
            PortForwardState::Starting | PortForwardState::Active { .. }
        )
    }
}

/// Cheap cloneable summary of one managed port forward for UI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardSnapshot {
    pub id: PortForwardId,
    pub spec: PortForwardSpec,
    pub state: PortForwardState,
    pub started_at: Instant,
}

impl PortForwardSnapshot {
    /// Local address string (`127.0.0.1:<port>`) when active, or `None` if not yet bound.
    pub fn local_address(&self) -> Option<String> {
        match self.state {
            PortForwardState::Active { bound_local_port } => Some(format!(
                "{}:{bound_local_port}",
                self.spec.bind_address.as_str()
            )),
            _ => None,
        }
    }
}

/// Build validated `kubectl port-forward` arguments:
/// `[--context, ctx,] "port-forward", "--address", "127.0.0.1", "-n", ns, "pod/<pod>", "<local>:<remote>"`.
pub fn build_kubectl_port_forward_args(
    spec: &PortForwardSpec,
) -> Result<Vec<String>, ContainerError> {
    let mut args = kube_context_args(spec.context.as_deref())?;
    if !validate_k8s_identifier(&spec.namespace) {
        return Err(ContainerError::InvalidIdentifier(
            "namespace is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if !validate_k8s_identifier(&spec.pod) {
        return Err(ContainerError::InvalidIdentifier(
            "pod name is empty, starts with '-', or has disallowed characters".into(),
        ));
    }
    if spec.remote_port == 0 {
        return Err(ContainerError::InvalidIdentifier(
            "remote port must be between 1 and 65535".into(),
        ));
    }
    args.extend([
        "port-forward".to_string(),
        "--address".to_string(),
        spec.bind_address.as_str().to_string(),
        "-n".to_string(),
        spec.namespace.clone(),
        format!("pod/{}", spec.pod),
        format!("{}:{}", spec.local_port, spec.remote_port),
    ]);
    Ok(args)
}

/// Parse the bound local port from a `kubectl port-forward` stdout line such as:
/// `Forwarding from 127.0.0.1:54321 -> 8080` or `Forwarding from [::1]:54321 -> 8080`.
pub fn parse_port_forward_bound_port(line: &str) -> Option<u16> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("Forwarding from ")?;
    let local_part = rest.split("->").next()?.trim();
    let port_str = if let Some(after_bracket) = local_part.strip_prefix('[') {
        let (_, port) = after_bracket.split_once("]:")?;
        port
    } else {
        let (_, port) = local_part.rsplit_once(':')?;
        port
    };
    let port: u16 = port_str.trim().parse().ok()?;
    (port != 0).then_some(port)
}

enum ChildLifecycle {
    Running(Child),
    Reaped,
}

struct ProcessKillHandle {
    stop_requested: Arc<AtomicBool>,
    lifecycle: Arc<Mutex<ChildLifecycle>>,
    #[cfg(windows)]
    job: Arc<Mutex<Option<crate::winjob::OwnedHandle>>>,
}

impl ProcessKillHandle {
    fn kill_and_reap(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        {
            if let Ok(mut j) = self.job.lock() {
                drop(j.take());
            }
        }
        // Synchronize Unix killpg with reaping: only signal while ChildLifecycle::Running
        // holds the un-reaped Child, so killpg can never target a recycled PID.
        if let Ok(mut guard) = self.lifecycle.lock() {
            let prev = std::mem::replace(&mut *guard, ChildLifecycle::Reaped);
            if let ChildLifecycle::Running(mut c) = prev {
                #[cfg(unix)]
                {
                    let pid = c.id() as libc::pid_t;
                    if pid > 0 {
                        // SAFETY: child was spawned into its own process group via setpgid(0, 0)
                        // and has not been reaped yet while we hold the lifecycle lock.
                        unsafe {
                            libc::killpg(pid, libc::SIGKILL);
                        }
                    }
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    /// Reap child non-blockingly after stdout EOF without holding the lifecycle lock across sleep,
    /// so a concurrent `kill_and_reap()` can always intervene promptly.
    fn wait_after_stdout_eof(&self) -> Option<std::process::ExitStatus> {
        loop {
            if self.stop_requested.load(Ordering::SeqCst) {
                return None;
            }
            {
                let mut guard = self
                    .lifecycle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match &mut *guard {
                    ChildLifecycle::Reaped => return None,
                    ChildLifecycle::Running(c) => match c.try_wait() {
                        Ok(Some(st)) => {
                            *guard = ChildLifecycle::Reaped;
                            #[cfg(windows)]
                            if let Ok(mut j) = self.job.lock() {
                                drop(j.take());
                            }
                            return Some(st);
                        }
                        Ok(None) => {}
                        Err(_) => {
                            *guard = ChildLifecycle::Reaped;
                            return None;
                        }
                    },
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

struct ForwardEntry {
    spec: PortForwardSpec,
    state: PortForwardState,
    started_at: Instant,
    kill: Option<Arc<ProcessKillHandle>>,
}

type ChangeCallback = Arc<dyn Fn() + Send + Sync>;

struct ManagerInner {
    next_id: u64,
    next_sub_id: u64,
    shutting_down: bool,
    entries: HashMap<PortForwardId, ForwardEntry>,
    listeners: HashMap<u64, ChangeCallback>,
}

/// Subscription handle returned by [`KubePortForwardManager::subscribe`]. Unsubscribes on drop.
pub struct PortForwardSubscription {
    inner: Arc<Mutex<ManagerInner>>,
    sub_id: u64,
}

impl Drop for PortForwardSubscription {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.listeners.remove(&self.sub_id);
        }
    }
}

/// Process-wide manager for active `kubectl port-forward` child processes.
pub struct KubePortForwardManager {
    inner: Arc<Mutex<ManagerInner>>,
}

impl Default for KubePortForwardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for KubePortForwardManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KubePortForwardManager")
            .field("active_count", &self.active_count())
            .finish()
    }
}

impl KubePortForwardManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ManagerInner {
                next_id: 1,
                next_sub_id: 1,
                shutting_down: false,
                entries: HashMap::new(),
                listeners: HashMap::new(),
            })),
        }
    }

    /// Register a callback invoked whenever any port-forward transitions state or is added/removed.
    /// Drop the returned handle to unsubscribe.
    pub fn subscribe(&self, cb: ChangeCallback) -> PortForwardSubscription {
        let sub_id = {
            let mut guard = self.lock_inner();
            let id = guard.next_sub_id;
            guard.next_sub_id = guard.next_sub_id.wrapping_add(1).max(1);
            guard.listeners.insert(id, cb);
            id
        };
        PortForwardSubscription {
            inner: Arc::clone(&self.inner),
            sub_id,
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, ManagerInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn notify_listeners_inner(inner: &Arc<Mutex<ManagerInner>>) {
        let cbs: Vec<ChangeCallback> = {
            let guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.listeners.values().cloned().collect()
        };
        for cb in cbs {
            cb();
        }
    }

    /// Start a managed `kubectl port-forward` for `spec`.
    pub fn start(&self, spec: PortForwardSpec) -> Result<PortForwardId, String> {
        let args = build_kubectl_port_forward_args(&spec).map_err(|e| e.to_string())?;
        self.start_command(spec, "kubectl", &args)
    }

    fn start_command(
        &self,
        spec: PortForwardSpec,
        program: &str,
        args: &[String],
    ) -> Result<PortForwardId, String> {
        self.start_command_with_hook(spec, program, args, |_| {})
    }

    fn start_command_with_hook(
        &self,
        spec: PortForwardSpec,
        program: &str,
        args: &[String],
        before_spawn: impl FnOnce(PortForwardId),
    ) -> Result<PortForwardId, String> {
        // Phase 1: Reserve slot under lock (checks shutting_down, cap, and duplicate local_port).
        let id = {
            let mut guard = self.lock_inner();
            if guard.shutting_down {
                return Err("port-forward manager is shutting down".into());
            }
            let live_count = guard.entries.values().filter(|e| e.state.is_live()).count();
            if live_count >= MAX_ACTIVE_PORT_FORWARDS {
                return Err(format!(
                    "port-forward limit reached ({MAX_ACTIVE_PORT_FORWARDS} active)"
                ));
            }
            if spec.local_port != 0 {
                let conflict = guard.entries.values().any(|e| {
                    e.state.is_live()
                        && (e.spec.local_port == spec.local_port
                            || matches!(
                                e.state,
                                PortForwardState::Active { bound_local_port }
                                    if bound_local_port == spec.local_port
                            ))
                });
                if conflict {
                    return Err(format!(
                        "local port {} is already used by another port forward",
                        spec.local_port
                    ));
                }
            }
            let id = PortForwardId(guard.next_id);
            guard.next_id = guard.next_id.wrapping_add(1).max(1);
            guard.entries.insert(
                id,
                ForwardEntry {
                    spec: spec.clone(),
                    state: PortForwardState::Starting,
                    started_at: Instant::now(),
                    kill: None,
                },
            );
            id
        };

        before_spawn(id);

        // Phase 2: Spawn child outside ManagerInner lock (avoids lock-order inversion with spawn_lock).
        let mut cmd = crate::platform::child_command(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setpgid(0, 0) is async-signal-safe and isolates the child in its own process group.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let spawn_res = {
            let _spawn_guard = crate::platform::spawn_lock();
            cmd.spawn()
        };

        let mut child = match spawn_res {
            Ok(c) => c,
            Err(e) => {
                let mut guard = self.lock_inner();
                guard.entries.remove(&id);
                drop(guard);
                Self::notify_listeners_inner(&self.inner);
                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                    format!("{program} CLI is not installed")
                } else {
                    sanitize_text(&e.to_string(), 200)
                };
                return Err(msg);
            }
        };

        #[cfg(windows)]
        let job = {
            use std::os::windows::io::AsRawHandle;
            crate::winjob::new_kill_on_close_job()
                .ok()
                .filter(|j| crate::winjob::assign(j, child.as_raw_handle()).is_ok())
        };

        let Some(stdout) = child.stdout.take() else {
            #[cfg(windows)]
            drop(job);
            let _ = child.kill();
            let _ = child.wait();
            let mut guard = self.lock_inner();
            guard.entries.remove(&id);
            return Err("missing stdout pipe".into());
        };
        let stderr = child.stderr.take();

        let kill = Arc::new(ProcessKillHandle {
            stop_requested: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(Mutex::new(ChildLifecycle::Running(child))),
            #[cfg(windows)]
            job: Arc::new(Mutex::new(job)),
        });

        // Phase 3: Attach kill handle only if not shutting down AND entry is still live (not stopped
        // while spawn was in flight).
        {
            let mut guard = self.lock_inner();
            if guard.shutting_down {
                guard.entries.remove(&id);
                drop(guard);
                kill.kill_and_reap();
                return Err("port-forward manager is shutting down".into());
            }
            if let Some(entry) = guard.entries.get_mut(&id)
                && entry.state.is_live()
            {
                entry.kill = Some(Arc::clone(&kill));
            } else {
                drop(guard);
                kill.kill_and_reap();
                return Err("port-forward was cancelled".into());
            }
        }
        Self::notify_listeners_inner(&self.inner);

        // Phase 4: Spawn stderr drainer and stdout monitor threads.
        let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();
        if std::thread::Builder::new()
            .name(format!("kube-pf-err-{}", id.0))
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
            kill.kill_and_reap();
            let mut guard = self.lock_inner();
            guard.entries.remove(&id);
            drop(guard);
            Self::notify_listeners_inner(&self.inner);
            return Err("failed to start port-forward stderr reader".into());
        }

        let inner_mon = Arc::clone(&self.inner);
        let kill_mon = Arc::clone(&kill);
        if std::thread::Builder::new()
            .name(format!("kube-pf-mon-{}", id.0))
            .stack_size(crate::IO_THREAD_STACK)
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line_buf = Vec::new();
                loop {
                    line_buf.clear();
                    let n = {
                        let mut limited = reader.by_ref().take(MAX_STDOUT_LINE_BYTES as u64);
                        limited.read_until(b'\n', &mut line_buf).unwrap_or(0)
                    };
                    if n == 0 {
                        break;
                    }
                    // If line exceeded cap without newline, discard ONLY through the next '\n'
                    // using fill_buf/consume so bytes of the following line are never lost.
                    if line_buf.len() >= MAX_STDOUT_LINE_BYTES && !line_buf.ends_with(b"\n") {
                        loop {
                            let (found, n_consume) = match reader.fill_buf() {
                                Ok([]) | Err(_) => (true, 0),
                                Ok(buf) => match memchr::memchr(b'\n', buf) {
                                    Some(pos) => (true, pos + 1),
                                    None => (false, buf.len()),
                                },
                            };
                            reader.consume(n_consume);
                            if found {
                                break;
                            }
                        }
                    }
                    let line = String::from_utf8_lossy(&line_buf);
                    if let Some(bound_port) = parse_port_forward_bound_port(&line) {
                        let transitioned = {
                            let mut guard = inner_mon
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if let Some(entry) = guard.entries.get_mut(&id)
                                && matches!(entry.state, PortForwardState::Starting)
                            {
                                entry.state = PortForwardState::Active {
                                    bound_local_port: bound_port,
                                };
                                true
                            } else {
                                false
                            }
                        };
                        if transitioned {
                            Self::notify_listeners_inner(&inner_mon);
                        }
                    }
                }

                // Child stdout closed: reap safely without holding lock across waits or risking
                // PID reuse with killpg.
                let exit_status = kill_mon.wait_after_stdout_eof();

                let stderr_bytes = err_rx
                    .recv_timeout(Duration::from_millis(250))
                    .unwrap_or_default();

                let changed = {
                    let mut guard = inner_mon
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(entry) = guard.entries.get_mut(&id) {
                        if kill_mon.stop_requested.load(Ordering::SeqCst)
                            || matches!(entry.state, PortForwardState::Stopped)
                        {
                            entry.state = PortForwardState::Stopped;
                            false
                        } else {
                            let err_text =
                                sanitize_text(&String::from_utf8_lossy(&stderr_bytes), 200);
                            let was_starting = matches!(entry.state, PortForwardState::Starting);
                            let failed = exit_status.is_some_and(|st| !st.success())
                                || was_starting
                                || !err_text.is_empty();
                            entry.state = if failed {
                                if !err_text.is_empty() {
                                    PortForwardState::Failed(err_text)
                                } else if let Some(st) = exit_status {
                                    PortForwardState::Failed(format!("kubectl exited with {st}"))
                                } else {
                                    PortForwardState::Failed(
                                        "port-forward ended before binding".into(),
                                    )
                                }
                            } else {
                                PortForwardState::Stopped
                            };
                            entry.kill = None;
                            true
                        }
                    } else {
                        false
                    }
                };
                if changed {
                    Self::notify_listeners_inner(&inner_mon);
                }
            })
            .is_err()
        {
            kill.kill_and_reap();
            let mut guard = self.lock_inner();
            guard.entries.remove(&id);
            drop(guard);
            Self::notify_listeners_inner(&self.inner);
            return Err("failed to start port-forward monitor".into());
        }

        Ok(id)
    }

    /// Stop a single active/starting port forward. Returns `true` if it existed and was live.
    pub fn stop(&self, id: PortForwardId) -> bool {
        let kill = {
            let mut guard = self.lock_inner();
            let Some(entry) = guard.entries.get_mut(&id) else {
                return false;
            };
            let was_live = entry.state.is_live();
            entry.state = PortForwardState::Stopped;
            let k = entry.kill.take();
            if !was_live {
                return false;
            }
            k
        };
        if let Some(k) = kill {
            k.kill_and_reap();
        }
        Self::notify_listeners_inner(&self.inner);
        true
    }

    /// Remove a non-live (`Stopped` or `Failed`) entry from the display list.
    pub fn dismiss(&self, id: PortForwardId) -> bool {
        let (removed, stray_kill) = {
            let mut guard = self.lock_inner();
            match guard.entries.get(&id) {
                Some(entry) if !entry.state.is_live() => {
                    let removed = guard.entries.remove(&id);
                    (true, removed.and_then(|e| e.kill))
                }
                _ => (false, None),
            }
        };
        if let Some(k) = stray_kill {
            k.kill_and_reap();
        }
        if removed {
            Self::notify_listeners_inner(&self.inner);
        }
        removed
    }

    /// Stop all currently active/starting port forwards (manager remains usable for new forwards).
    pub fn stop_all(&self) {
        let kills: Vec<Arc<ProcessKillHandle>> = {
            let mut guard = self.lock_inner();
            let mut out = Vec::new();
            for entry in guard.entries.values_mut() {
                if entry.state.is_live() {
                    entry.state = PortForwardState::Stopped;
                }
                if let Some(k) = entry.kill.take() {
                    out.push(k);
                }
            }
            out
        };
        for k in kills {
            k.kill_and_reap();
        }
        Self::notify_listeners_inner(&self.inner);
    }

    /// Permanently shut down the manager (app quit): stops all forwards and rejects future starts.
    pub fn shutdown_all(&self) {
        let kills: Vec<Arc<ProcessKillHandle>> = {
            let mut guard = self.lock_inner();
            guard.shutting_down = true;
            let mut out = Vec::new();
            for entry in guard.entries.values_mut() {
                entry.state = PortForwardState::Stopped;
                if let Some(k) = entry.kill.take() {
                    out.push(k);
                }
            }
            guard.entries.clear();
            guard.listeners.clear();
            out
        };
        for k in kills {
            k.kill_and_reap();
        }
    }

    /// Snapshot of all tracked port forwards, sorted by `id`.
    pub fn list(&self) -> Vec<PortForwardSnapshot> {
        let guard = self.lock_inner();
        let mut out: Vec<PortForwardSnapshot> = guard
            .entries
            .iter()
            .map(|(id, e)| PortForwardSnapshot {
                id: *id,
                spec: e.spec.clone(),
                state: e.state.clone(),
                started_at: e.started_at,
            })
            .collect();
        out.sort_by_key(|s| s.id);
        out
    }

    /// Count of live (`Starting` + `Active`) port forwards.
    pub fn active_count(&self) -> usize {
        let guard = self.lock_inner();
        guard.entries.values().filter(|e| e.state.is_live()).count()
    }

    /// Whether any live entries exist (used by app quit to decide whether background stop is needed).
    pub fn has_live_forwards(&self) -> bool {
        self.active_count() > 0
    }
}

impl Drop for KubePortForwardManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(local_port: u16, remote_port: u16) -> PortForwardSpec {
        PortForwardSpec {
            context: Some("prod@eks".into()),
            namespace: "shop".into(),
            pod: "api-0".into(),
            local_port,
            remote_port,
            bind_address: PortForwardBind::Localhost,
        }
    }

    #[test]
    fn port_forward_args_enforce_localhost_pod_prefix_and_validation() {
        let args = build_kubectl_port_forward_args(&sample_spec(8080, 80)).unwrap();
        assert_eq!(
            args,
            vec![
                "--context",
                "prod@eks",
                "port-forward",
                "--address",
                "127.0.0.1",
                "-n",
                "shop",
                "pod/api-0",
                "8080:80",
            ]
        );

        // Ephemeral local port (0) is allowed; remote_port 0 is rejected.
        let eph = build_kubectl_port_forward_args(&sample_spec(0, 5432)).unwrap();
        assert_eq!(eph.last().map(String::as_str), Some("0:5432"));
        assert!(build_kubectl_port_forward_args(&sample_spec(8080, 0)).is_err());

        // Option injection & resource-type confusion rejected.
        let mut bad = sample_spec(8080, 80);
        bad.pod = "svc/evil".into();
        assert!(build_kubectl_port_forward_args(&bad).is_err());

        let mut bad_ns = sample_spec(8080, 80);
        bad_ns.namespace = "-all".into();
        assert!(build_kubectl_port_forward_args(&bad_ns).is_err());

        let mut bad_ctx = sample_spec(8080, 80);
        bad_ctx.context = Some("--kubeconfig=/tmp/x".into());
        assert!(build_kubectl_port_forward_args(&bad_ctx).is_err());
    }

    #[test]
    fn parses_kubectl_forwarding_from_lines() {
        assert_eq!(
            parse_port_forward_bound_port("Forwarding from 127.0.0.1:54321 -> 8080"),
            Some(54321)
        );
        assert_eq!(
            parse_port_forward_bound_port("  Forwarding from [::1]:8080 -> 80  \r\n"),
            Some(8080)
        );
        assert_eq!(
            parse_port_forward_bound_port("Forwarding from 127.0.0.1:0 -> 80"),
            None
        );
        assert_eq!(
            parse_port_forward_bound_port("Handling connection for 8080"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn manager_lifecycle_start_active_duplicate_stop_and_shutdown() {
        let mgr = KubePortForwardManager::new();
        let (tx, rx) = mpsc::channel::<()>();
        let _sub = mgr.subscribe(Arc::new(move || {
            let _ = tx.send(());
        }));

        let spec = sample_spec(18080, 80);
        let id = mgr
            .start_command(
                spec.clone(),
                "sh",
                &[
                    "-c".into(),
                    "echo 'Forwarding from 127.0.0.1:18080 -> 80'; sleep 30".into(),
                ],
            )
            .expect("spawn fake forwarder");

        // Wait up to 2s for transition Starting -> Active { 18080 }.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut active = false;
        while Instant::now() < deadline {
            if let Some(snap) = mgr.list().into_iter().find(|s| s.id == id)
                && snap.state
                    == (PortForwardState::Active {
                        bound_local_port: 18080,
                    })
            {
                assert_eq!(snap.local_address().as_deref(), Some("127.0.0.1:18080"));
                active = true;
                break;
            }
            let _ = rx.recv_timeout(Duration::from_millis(50));
        }
        assert!(
            active,
            "forward must transition to Active: {:?}",
            mgr.list()
        );
        assert_eq!(mgr.active_count(), 1);

        // Duplicate explicit local port is rejected while active.
        let dup = mgr.start_command(spec.clone(), "sh", &["-c".into(), "sleep 1".into()]);
        assert!(dup.is_err());

        // Stop kills the child promptly without waiting 30s.
        let stop_start = Instant::now();
        assert!(mgr.stop(id));
        assert!(stop_start.elapsed() < Duration::from_secs(2));
        assert_eq!(mgr.active_count(), 0);
        assert!(mgr.dismiss(id));
        assert!(mgr.list().is_empty());

        // Shutdown prevents any new forwards.
        mgr.shutdown_all();
        let after = mgr.start_command(sample_spec(0, 80), "sh", &["-c".into(), "sleep 1".into()]);
        assert!(after.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn manager_records_sanitized_stderr_on_immediate_failure() {
        let mgr = KubePortForwardManager::new();
        let (tx, rx) = mpsc::channel::<()>();
        let _sub = mgr.subscribe(Arc::new(move || {
            let _ = tx.send(());
        }));

        let id = mgr
            .start_command(
                sample_spec(0, 80),
                "sh",
                &[
                    "-c".into(),
                    "printf '\\033[31merror: unable to listen on port\\n' >&2; exit 1".into(),
                ],
            )
            .expect("spawn failing forwarder");

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut failed_msg = None;
        while Instant::now() < deadline {
            if let Some(snap) = mgr.list().into_iter().find(|s| s.id == id)
                && let PortForwardState::Failed(msg) = snap.state
            {
                failed_msg = Some(msg);
                break;
            }
            let _ = rx.recv_timeout(Duration::from_millis(50));
        }
        let msg = failed_msg.expect("expected Failed state");
        assert!(msg.contains("unable to listen on port"), "{msg}");
        assert!(
            !msg.contains('\x1b'),
            "control chars must be scrubbed: {msg:?}"
        );
        assert_eq!(mgr.active_count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn stop_racing_with_spawn_cancels_and_reaps_without_leaking_child() {
        let mgr = KubePortForwardManager::new();
        let res = mgr.start_command_with_hook(
            sample_spec(18181, 80),
            "sh",
            &[
                "-c".into(),
                "echo 'Forwarding from 127.0.0.1:18181 -> 80'; sleep 30".into(),
            ],
            |id| {
                // Simulate stop() arriving between Phase 1 reservation and Phase 3 attach.
                assert!(mgr.stop(id));
            },
        );
        assert!(
            matches!(res, Err(ref m) if m.contains("cancelled")),
            "expected cancellation error, got {res:?}"
        );
        assert_eq!(mgr.active_count(), 0);
        for snap in mgr.list() {
            assert_eq!(snap.state, PortForwardState::Stopped);
            assert!(mgr.dismiss(snap.id));
        }
    }

    #[cfg(unix)]
    #[test]
    fn overlong_stdout_line_does_not_eat_following_forwarding_line() {
        let mgr = KubePortForwardManager::new();
        let (tx, rx) = mpsc::channel::<()>();
        let _sub = mgr.subscribe(Arc::new(move || {
            let _ = tx.send(());
        }));
        let id = mgr
            .start_command(
                sample_spec(19090, 80),
                "sh",
                &[
                    "-c".into(),
                    "head -c 5000 /dev/zero | tr '\\0' 'x'; printf '\\nForwarding from 127.0.0.1:19090 -> 80\\n'; sleep 30".into(),
                ],
            )
            .expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut bound = None;
        while Instant::now() < deadline {
            if let Some(snap) = mgr.list().into_iter().find(|s| s.id == id)
                && let PortForwardState::Active { bound_local_port } = snap.state
            {
                bound = Some(bound_local_port);
                break;
            }
            let _ = rx.recv_timeout(Duration::from_millis(50));
        }
        assert_eq!(bound, Some(19090));
        mgr.stop(id);
    }
}
