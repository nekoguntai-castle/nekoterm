//! A telnet or serial bookmark (or quick-connect text) turned into what a tab needs: the plan, the
//! engine options for a given window size, and the saved login password.
//!
//! The telnet login password follows the two secret invariants like an SSH password:
//! * it is read with the lock token taken before decrypting and held in a `Leased` cell, so it is
//!   wiped when the vault locks and a result that arrives after a lock is discarded
//!   (`nekoterm_store::lease`); the login automation asks the lease at the moment of use and is
//!   cancelled, not fed a stale password, when it is gone;
//! * it is only read when saved for this destination (host, port, user name, telnet)
//!   (`nekoterm_store::binding`): `read_secret` answers `Unbound` otherwise.

use crate::app::Services;
use crate::connect::flow::Prepared;
use nekoterm_core::serial::{
    DataBits, Eol, FlowControl, Parity, Reconnect, SerialOptions, StopBits,
};
use nekoterm_core::telnet::{
    BinaryPolicy, LoginField, LoginScript, Secret, TelnetOptions, TxCr, valid_env,
};
use nekoterm_store::lease::Leased;
use nekoterm_store::model::{
    LogOverrides, SerialEol, SerialFlow, SerialParity, SerialSession, TelnetBinary, TelnetEnter,
    TelnetSession,
};
use nekoterm_store::secrets::{BackendKind, BackendState};
use nekoterm_store::{Bookmark, SecretKey, SecretRead, Session};
use std::sync::Arc;
use zeroize::Zeroizing;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Telnet,
    Serial,
}

impl StreamKind {
    pub fn label(&self) -> &'static str {
        match self {
            StreamKind::Telnet => "telnet",
            StreamKind::Serial => "serial",
        }
    }
}

/// The saved login password of a telnet bookmark, in a lease (invariant 1).
pub type LoginPassword = Arc<Leased<Zeroizing<String>>>;

/// The protocol-specific settings of a [`StreamPlan`]. Replaces split `kind`/`telnet`/`serial`/
/// `password` fields so contradictory combinations (e.g. `Serial` with a login password) are
/// unrepresentable.
#[derive(Clone)]
pub enum StreamTarget {
    Telnet {
        session: TelnetSession,
        password: Option<LoginPassword>,
    },
    Serial(SerialSession),
}

/// Everything a telnet or serial tab connects from. Cloning shares the (leased) password.
#[derive(Clone)]
pub struct StreamPlan {
    pub target: StreamTarget,
    pub label: String,
    pub bookmark_id: Option<String>,
    /// What was fingerprinted for this connection (`connect::flow::prepare` sets it for a
    /// bookmark; `None` for quick connect and the command line).
    pub trust: Option<Box<crate::binding_trust::Trust>>,
    pub log: Option<LogOverrides>,
    /// The bookmark's profile and appearance overrides (theme, font).
    pub terminal: crate::appearance::Layers,
    /// Said in the tab when it opens (a saved password that was not used, ...).
    pub notices: Vec<String>,
    /// A private quick connect (see `SshStart::private`).
    pub private: bool,
    /// A password that comes from an external password manager (looked up before dialling).
    pub external: crate::ext_connect::External,
}

impl std::fmt::Debug for StreamPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamPlan")
            .field("kind", &self.kind())
            .field("label", &self.label)
            .field("password", &self.password().is_some())
            .finish()
    }
}

impl StreamPlan {
    pub fn kind(&self) -> StreamKind {
        match &self.target {
            StreamTarget::Telnet { .. } => StreamKind::Telnet,
            StreamTarget::Serial(_) => StreamKind::Serial,
        }
    }

    pub fn telnet(&self) -> Option<&TelnetSession> {
        match &self.target {
            StreamTarget::Telnet { session, .. } => Some(session),
            StreamTarget::Serial(_) => None,
        }
    }

    pub fn serial(&self) -> Option<&SerialSession> {
        match &self.target {
            StreamTarget::Serial(s) => Some(s),
            StreamTarget::Telnet { .. } => None,
        }
    }

    pub fn password(&self) -> Option<&LoginPassword> {
        match &self.target {
            StreamTarget::Telnet { password, .. } => password.as_ref(),
            StreamTarget::Serial(_) => None,
        }
    }

    pub fn set_password(&mut self, pw: Option<LoginPassword>) {
        if let StreamTarget::Telnet { password, .. } = &mut self.target {
            *password = pw;
        }
    }

    /// What to show as the host in lists, titles and log names.
    pub fn host(&self) -> String {
        match &self.target {
            StreamTarget::Telnet { session, .. } => session.host.clone(),
            StreamTarget::Serial(s) => s.port.clone(),
        }
    }

    /// `host:port` / the device, for history and status.
    pub fn target(&self) -> String {
        match &self.target {
            StreamTarget::Telnet { session, .. } => format!("{}:{}", session.host, session.port),
            StreamTarget::Serial(s) => format!("{} @ {}", s.port, s.baud),
        }
    }

    /// The saved password was decrypted under a lock that has since been taken.
    pub fn is_stale(&self) -> bool {
        self.password().is_some_and(|p| p.was_wiped_by_lock())
    }

    /// The session starts with a login automation (a user name or a saved password to answer with).
    pub fn has_login_automation(&self) -> bool {
        match &self.target {
            StreamTarget::Telnet { session, password } => session
                .login
                .as_ref()
                .is_some_and(|l| !l.username.is_empty() || password.is_some()),
            StreamTarget::Serial(_) => false,
        }
    }

    /// Drop the saved password now (login finished, or the tab went away).
    pub fn release_password(&self) {
        if let Some(p) = self.password() {
            p.release();
        }
    }

    pub fn from_telnet(
        label: String,
        bookmark_id: Option<String>,
        t: TelnetSession,
        log: Option<LogOverrides>,
    ) -> StreamPlan {
        StreamPlan {
            target: StreamTarget::Telnet {
                session: t,
                password: None,
            },
            label,
            bookmark_id,
            trust: None,
            log,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        }
    }

    pub fn from_serial(
        label: String,
        bookmark_id: Option<String>,
        s: SerialSession,
        log: Option<LogOverrides>,
    ) -> StreamPlan {
        StreamPlan {
            target: StreamTarget::Serial(s),
            label,
            bookmark_id,
            trust: None,
            log,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Engine options
// ---------------------------------------------------------------------------

pub fn telnet_options(plan: &StreamPlan, cols: u16, rows: u16) -> Option<TelnetOptions> {
    let StreamTarget::Telnet {
        session: t,
        password,
    } = &plan.target
    else {
        return None;
    };
    let mut o = TelnetOptions::new(cols, rows);
    o.term = t.term.clone();
    o.binary = match t.binary {
        TelnetBinary::Refuse => BinaryPolicy::Refuse,
        TelnetBinary::Accept => BinaryPolicy::Accept,
        TelnetBinary::Request => BinaryPolicy::Request,
    };
    o.tx_cr = match t.enter {
        TelnetEnter::CrNul => TxCr::CrNul,
        TelnetEnter::CrLf => TxCr::CrLf,
        TelnetEnter::Raw => TxCr::Raw,
    };
    o.rx_lf_to_crlf = t.lf_to_crlf;
    if let Some(secs) = t.connect_timeout_secs {
        o.connect_timeout = std::time::Duration::from_secs(u64::from(secs.max(1)));
    }
    match t.keepalive_secs {
        Some(0) => o.keepalive = None,
        Some(secs) => o.keepalive = Some(std::time::Duration::from_secs(u64::from(secs))),
        None => {}
    }
    o.env = t
        .env
        .iter()
        .filter(|(k, v)| valid_env(k, v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(l) = &t.login {
        let user = l.username.clone();
        let lease = password.clone();
        if !user.is_empty() || lease.is_some() {
            let mut script = LoginScript::user_password();
            script.require_remote_echo = l.require_remote_echo;
            // Without a saved password only the user name is answered; the password is typed by hand.
            if lease.is_none() {
                script.steps.truncate(1);
            }
            // Without a user name the user types it, and the password step stays armed.
            if user.is_empty() && script.steps.len() > 1 {
                script.steps.remove(0);
            }
            o.login = Some((
                script,
                Box::new(move |f: &LoginField| match f {
                    LoginField::Username => (!user.is_empty()).then(|| Secret::new(user.as_str())),
                    // The lease is asked now: a vault locked since it was read answers `None`, and the
                    // automation is cancelled instead of sending a password that outlived its lock.
                    LoginField::Password => lease
                        .as_ref()
                        .and_then(|l| l.with(|s| Secret::new(s.as_str()))),
                    LoginField::Other(_) => None,
                }),
            ));
        }
    }
    Some(o)
}

fn eol(e: SerialEol) -> Eol {
    match e {
        SerialEol::Keep => Eol::Keep,
        SerialEol::LfToCrLf => Eol::LfToCrLf,
        SerialEol::CrToCrLf => Eol::CrToCrLf,
        SerialEol::AnyToCrLf => Eol::AnyToCrLf,
        SerialEol::CrToLf => Eol::CrToLf,
    }
}

/// What the user changed on the serial bar of a tab (baud, DTR, RTS), kept by the tab so that a
/// reconnect it asks for opens the new session the way the old one was left, not from the saved
/// bookmark (audit 5 F3). One owner (the tab's view), one writer (a change the port accepted); it is
/// dropped when the bookmark itself was edited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SerialOverrides {
    pub baud: Option<u32>,
    pub dtr: Option<bool>,
    pub rts: Option<bool>,
}

impl SerialOverrides {
    /// The saved settings with the bar's changes laid over them.
    pub fn apply(&self, s: &SerialSession) -> SerialSession {
        let mut s = s.clone();
        if let Some(b) = self.baud {
            s.baud = b;
        }
        if self.dtr.is_some() {
            s.dtr = self.dtr;
        }
        if self.rts.is_some() {
            s.rts = self.rts;
        }
        s
    }

    /// The bar shows this line differently from the saved bookmark. A level nobody saved is high.
    pub fn baud_changed(&self, saved: &SerialSession) -> bool {
        self.baud.is_some_and(|b| b != saved.baud)
    }
    pub fn dtr_changed(&self, saved: &SerialSession) -> bool {
        self.dtr.is_some_and(|l| l != saved.dtr.unwrap_or(true))
    }
    pub fn rts_changed(&self, saved: &SerialSession) -> bool {
        self.rts.is_some_and(|l| l != saved.rts.unwrap_or(true))
    }
}

pub fn serial_options(s: &SerialSession) -> SerialOptions {
    let mut o = SerialOptions::new(s.baud);
    o.settings.data_bits = match s.data_bits {
        5 => DataBits::Five,
        6 => DataBits::Six,
        7 => DataBits::Seven,
        _ => DataBits::Eight,
    };
    o.settings.parity = match s.parity {
        SerialParity::None => Parity::None,
        SerialParity::Odd => Parity::Odd,
        SerialParity::Even => Parity::Even,
    };
    o.settings.stop_bits = if s.stop_bits == 2 {
        StopBits::Two
    } else {
        StopBits::One
    };
    o.settings.flow = match s.flow {
        SerialFlow::None => FlowControl::None,
        SerialFlow::RtsCts => FlowControl::RtsCts,
        SerialFlow::XonXoff => FlowControl::XonXoff,
    };
    o.rx_eol = eol(s.rx_eol);
    o.tx_eol = eol(s.tx_eol);
    o.local_echo = s.local_echo;
    o.dtr = s.dtr;
    o.rts = s.rts;
    o.announce = true;
    if s.reconnect {
        o.reconnect = Some(Reconnect {
            same_device_only: s.same_device_only,
            ..Reconnect::default()
        });
    }
    o
}

// ---------------------------------------------------------------------------
// Preparing a bookmark (blocking: run on a background thread)
// ---------------------------------------------------------------------------

/// The telnet or serial half of "connect from a bookmark" (see `connect::flow::prepare`). `token` was
/// taken before anything was decrypted.
pub fn prepare(
    services: &Services,
    bookmark: Bookmark,
    token: nekoterm_store::lease::LockToken,
) -> Prepared {
    let title = bookmark.title.clone();
    let label = if title.is_empty() {
        "session".to_string()
    } else {
        title.clone()
    };
    let id = bookmark.id.clone();
    match bookmark.session.clone() {
        Session::Serial(s) => match s.problem() {
            Some(why) => Prepared::Failed(format!("\"{title}\": {why}.")),
            None => {
                let mut plan = StreamPlan::from_serial(label, Some(id), s, bookmark.log.clone());
                plan.terminal = crate::appearance::Layers::of(&bookmark);
                Prepared::Stream(Box::new(plan))
            }
        },
        Session::Telnet(t) => {
            if let Some(why) = t.problem() {
                return Prepared::Failed(format!("\"{title}\": {why}."));
            }
            let mut plan =
                StreamPlan::from_telnet(label, Some(id.clone()), t.clone(), bookmark.log.clone());
            plan.terminal = crate::appearance::Layers::of(&bookmark);
            if t.login.is_none()
                || bookmark
                    .external_refs
                    .contains_key(nekoterm_store::secrets::slots::PASSWORD)
            {
                return Prepared::Stream(Box::new(plan));
            }
            let store = services.store();
            let secrets = match services.secret_store() {
                Ok(s) => s,
                Err(e) => {
                    plan.notices.push(format!(
                        "Saved passwords are unavailable: {}",
                        crate::app::describe_store_error(&e)
                    ));
                    return Prepared::Stream(Box::new(plan));
                }
            };
            // With the vault, look at the key names first: an unlock is only needed when this
            // bookmark really has a saved password.
            if secrets.kind() == BackendKind::Vault {
                let keys = store.vault().list_keys().unwrap_or_default();
                if !keys
                    .iter()
                    .any(|k| k.owner == id && k.slot == nekoterm_store::secrets::slots::PASSWORD)
                {
                    return Prepared::Stream(Box::new(plan));
                }
                match secrets.state() {
                    Ok(BackendState::Ready) => {}
                    Ok(BackendState::Locked) => {
                        return Prepared::NeedsUnlock {
                            bookmark_title: title,
                        };
                    }
                    Ok(BackendState::NotInitialised) => return Prepared::Stream(Box::new(plan)),
                    Err(e) => plan.notices.push(crate::app::describe_store_error(&e)),
                }
            }
            match store.read_secret(secrets.as_ref(), &SecretKey::password(&id), Some(&bookmark)) {
                Ok(SecretRead::Value(v)) if !v.is_empty() => {
                    plan.set_password(Some(
                        store.lease(token, Zeroizing::new(v.expose().to_string())),
                    ));
                    if plan.is_stale() {
                        return Prepared::NeedsUnlock { bookmark_title: title };
                    }
                }
                Ok(SecretRead::Unbound) => plan.notices.push(format!(
                    "The saved password for {label_} was not used: it was saved for a different address or user name. Enter it again.",
                    label_ = plan.label
                )),
                Ok(_) => {}
                Err(nekoterm_store::Error::VaultLocked | nekoterm_store::Error::VaultChanged) => return Prepared::NeedsUnlock { bookmark_title: title },
                Err(e) => {
                    if matches!(e, nekoterm_store::Error::BackendChanged) {
                        services.forget_secret_store();
                    }
                    plan.notices.push(format!("Saved passwords could not be read: {}", crate::app::describe_store_error(&e)));
                }
            }
            Prepared::Stream(Box::new(plan))
        }
        _ => Prepared::Failed("This bookmark is not a telnet or serial session.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::Store;
    use nekoterm_store::model::TelnetLogin;

    fn telnet_with_login(user: &str) -> TelnetSession {
        TelnetSession {
            host: "h".into(),
            login: Some(TelnetLogin {
                username: user.into(),
                require_remote_echo: true,
                extra: Default::default(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn telnet_fields_map_to_the_engine_options() {
        let t = TelnetSession {
            host: "h".into(),
            term: "vt100".into(),
            binary: TelnetBinary::Request,
            enter: TelnetEnter::CrLf,
            lf_to_crlf: true,
            env: [
                ("USER".to_string(), "x".to_string()),
                ("BAD NAME".to_string(), "y".to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let plan = StreamPlan::from_telnet("t".into(), None, t, None);
        let o = telnet_options(&plan, 100, 30).expect("options");
        assert_eq!((o.cols, o.rows, o.term.as_str()), (100, 30, "vt100"));
        assert_eq!(
            (o.binary, o.tx_cr, o.rx_lf_to_crlf),
            (BinaryPolicy::Request, TxCr::CrLf, true)
        );
        assert_eq!(
            o.env,
            vec![("USER".to_string(), "x".to_string())],
            "an invalid variable is dropped"
        );
        assert_eq!(o.connect_timeout, std::time::Duration::from_secs(15));
        assert_eq!(o.keepalive, Some(std::time::Duration::from_secs(60)));
        assert!(o.login.is_none());
    }

    #[test]
    fn telnet_timeout_and_keepalive_map_distinctly_from_defaults() {
        let custom = TelnetSession {
            host: "h".into(),
            connect_timeout_secs: Some(30),
            keepalive_secs: Some(120),
            ..Default::default()
        };
        let o = telnet_options(
            &StreamPlan::from_telnet("t".into(), None, custom, None),
            80,
            24,
        )
        .expect("options");
        assert_eq!(o.connect_timeout, std::time::Duration::from_secs(30));
        assert_eq!(o.keepalive, Some(std::time::Duration::from_secs(120)));

        // Some(0) explicitly disables TCP keepalive instead of collapsing to the 60 s default.
        let disabled = TelnetSession {
            host: "h".into(),
            connect_timeout_secs: None,
            keepalive_secs: Some(0),
            ..Default::default()
        };
        let o = telnet_options(
            &StreamPlan::from_telnet("t".into(), None, disabled, None),
            80,
            24,
        )
        .expect("options");
        assert_eq!(o.connect_timeout, std::time::Duration::from_secs(15));
        assert_eq!(o.keepalive, None);
    }

    #[test]
    fn login_automation_answers_with_the_user_and_the_leased_password() {
        let store = Store::open_in_memory().expect("store");
        let mut plan = StreamPlan::from_telnet("t".into(), None, telnet_with_login("admin"), None);
        plan.set_password(Some(
            store.lease(store.lock_token(), Zeroizing::new("pw".to_string())),
        ));
        let (script, mut provider) = telnet_options(&plan, 80, 24)
            .expect("options")
            .login
            .expect("login");
        assert_eq!(script.steps.len(), 2);
        assert!(script.require_remote_echo);
        assert_eq!(
            provider(&LoginField::Username).map(|s| format!("{s:?}")),
            Some("Secret(***)".to_string())
        );
        assert!(provider(&LoginField::Password).is_some());
        assert!(provider(&LoginField::Other("x".into())).is_none());
        // The vault locks: the very next question gets no password, so the automation is cancelled.
        plan.password().expect("lease").release();
        assert!(provider(&LoginField::Password).is_none());
    }

    #[test]
    fn a_lock_wipes_the_password_before_the_login_asks_for_it() {
        let store = Store::open_in_memory().expect("store");
        let v = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        v.init("correct horse battery").expect("init");
        let mut plan = StreamPlan::from_telnet("t".into(), None, telnet_with_login("admin"), None);
        let token = store.lock_token();
        plan.set_password(Some(store.lease(token, Zeroizing::new("pw".to_string()))));
        assert!(!plan.is_stale());
        v.lock();
        assert!(plan.is_stale(), "the lease was wiped by the lock");
        let (_, mut provider) = telnet_options(&plan, 80, 24)
            .expect("options")
            .login
            .expect("login");
        assert!(provider(&LoginField::Password).is_none());
        assert!(
            provider(&LoginField::Username).is_some(),
            "the user name is not a secret"
        );
    }

    #[test]
    fn without_a_saved_password_only_the_user_name_is_answered() {
        let plan = StreamPlan::from_telnet("t".into(), None, telnet_with_login("admin"), None);
        let (script, _) = telnet_options(&plan, 80, 24)
            .expect("options")
            .login
            .expect("login");
        assert_eq!(script.steps.len(), 1);
        let none = StreamPlan::from_telnet("t".into(), None, telnet_with_login(""), None);
        assert!(
            telnet_options(&none, 80, 24)
                .expect("options")
                .login
                .is_none(),
            "nothing to automate"
        );
    }

    #[test]
    fn serial_fields_map_to_the_engine_options() {
        let s = SerialSession {
            port: "/dev/ttyUSB0".into(),
            baud: 9600,
            data_bits: 7,
            parity: SerialParity::Even,
            stop_bits: 2,
            flow: SerialFlow::RtsCts,
            rx_eol: SerialEol::LfToCrLf,
            tx_eol: SerialEol::CrToCrLf,
            local_echo: true,
            dtr: Some(false),
            rts: Some(true),
            reconnect: true,
            same_device_only: false,
            ..Default::default()
        };
        let o = serial_options(&s);
        assert_eq!(o.settings.baud, 9600);
        assert_eq!(
            (
                o.settings.data_bits,
                o.settings.parity,
                o.settings.stop_bits,
                o.settings.flow
            ),
            (
                DataBits::Seven,
                Parity::Even,
                StopBits::Two,
                FlowControl::RtsCts
            )
        );
        assert_eq!(
            (o.rx_eol, o.tx_eol, o.local_echo, o.dtr, o.rts),
            (Eol::LfToCrLf, Eol::CrToCrLf, true, Some(false), Some(true))
        );
        let r = o.reconnect.expect("reconnect");
        assert!(!r.same_device_only);
        let plain = serial_options(&SerialSession {
            port: "p".into(),
            ..Default::default()
        });
        assert!(plain.reconnect.is_none());
        assert_eq!(
            (plain.settings.data_bits, plain.settings.stop_bits),
            (DataBits::Eight, StopBits::One)
        );
    }

    #[test]
    fn bar_changes_are_laid_over_the_saved_serial_settings() {
        let saved = SerialSession {
            port: "p".into(),
            baud: 9600,
            dtr: None,
            rts: Some(false),
            ..Default::default()
        };
        let none = SerialOverrides::default();
        assert_eq!(none.apply(&saved), saved);
        assert!(
            !none.baud_changed(&saved) && !none.dtr_changed(&saved) && !none.rts_changed(&saved)
        );
        let o = SerialOverrides {
            baud: Some(115_200),
            dtr: Some(false),
            rts: Some(false),
        };
        let s = o.apply(&saved);
        assert_eq!((s.baud, s.dtr, s.rts), (115_200, Some(false), Some(false)));
        assert_eq!(s.port, "p");
        let opts = serial_options(&s);
        assert_eq!(
            (opts.settings.baud, opts.dtr, opts.rts),
            (115_200, Some(false), Some(false))
        );
        // DTR was unsaved (high) and is now low: changed. RTS was saved low and is still low: not.
        assert!(o.baud_changed(&saved) && o.dtr_changed(&saved) && !o.rts_changed(&saved));
        // Setting a line back to what the bookmark has is no change.
        let back = SerialOverrides {
            baud: Some(9600),
            dtr: Some(true),
            ..Default::default()
        };
        assert!(!back.baud_changed(&saved) && !back.dtr_changed(&saved));
    }
}
