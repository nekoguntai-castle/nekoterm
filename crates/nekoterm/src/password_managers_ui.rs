//! The "Password managers" window (`DialogKind::PasswordManagers`): which external password
//! managers are on for this computer, how to reach them, and the token each one needs.
//!
//! * The settings (`ui.ext_secrets`) are machine-local and never exported or synced.
//! * Tokens are kept in the secret store (vault or system keychain), never in the settings.
//! * A setting changed elsewhere while the window is open is not overwritten.
//! * "Test" asks the manager with the values on screen. Nothing is started for one that is off.

use crate::app::{AppRequest, DialogKind, Services, describe_store_error, with_store};
use crate::dialogs::dialog_root_close;
use crate::ext_secrets_bridge::{self as bridge, BridgeError, SETTING_KEY};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{dialog_footer_centered, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, checkbox, message, section_title, segment, segmented};
use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, ParentElement, PathPromptOptions, Render, ScrollHandle, Styled, Subscription,
    Window, div, px,
};
use nekoterm_core::ext_secrets as core;
use nekoterm_store::ext_secrets::{
    BitwardenSettings, HashiCorpVaultSettings, KeePassXcSettings, OnePasswordSettings, PassSettings,
};
use nekoterm_store::{
    AppSettings, ExternalProvider, ExternalSecretsSettings, ExternalToken, SecretString,
    VaultServer,
};
use zeroize::Zeroizing;

/// The managers this system can use: `pass` is not offered on Windows.
pub fn offered() -> Vec<ExternalProvider> {
    ExternalProvider::ALL
        .into_iter()
        .filter(|p| *p != ExternalProvider::UnixPass || cfg!(unix))
        .collect()
}

fn token_of(p: ExternalProvider) -> Option<ExternalToken> {
    match p {
        ExternalProvider::Bitwarden => Some(ExternalToken::BitwardenSession),
        ExternalProvider::KeePassXc => Some(ExternalToken::KeePassXcPassword),
        ExternalProvider::HashiCorpVault => Some(ExternalToken::VaultToken),
        ExternalProvider::OnePassword | ExternalProvider::UnixPass => None,
    }
}

fn token_name(t: ExternalToken) -> &'static str {
    match t {
        ExternalToken::BitwardenSession => "Bitwarden session key",
        ExternalToken::KeePassXcPassword => "KeePassXC database password",
        ExternalToken::VaultToken => "Vault token",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Checking,
    Saved,
    NotSaved,
    VaultLocked,
    /// The storage did not answer: nothing is known.
    Unreadable,
}

fn locked(e: &nekoterm_store::Error) -> bool {
    matches!(
        e,
        nekoterm_store::Error::VaultLocked | nekoterm_store::Error::VaultNotInitialised
    )
}

/// Run `work` with the secret store, once more if the storage changed under it.
fn with_secrets<T>(
    svc: &Services,
    work: impl Fn(&dyn nekoterm_store::SecretStore) -> nekoterm_store::Result<T>,
) -> nekoterm_store::Result<T> {
    let once = || work(&*svc.secret_store()?);
    match once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            once()
        }
        r => r,
    }
}

/// Whether a token is saved, and for the Vault token the server it was saved for.
fn presence(svc: &Services, token: ExternalToken) -> (Presence, Option<VaultServer>) {
    if token == ExternalToken::VaultToken {
        let found = with_secrets(svc, |ss| svc.store().saved_vault_server(ss));
        return match found {
            Ok(found) => (presence_of(Ok(found.is_some())), found.flatten()),
            Err(e) => (presence_of(Err(e)), None),
        };
    }
    let found = with_secrets(svc, |ss| {
        Ok(ss.get(&svc.store().ext_secret_token_key(token)?)?.is_some())
    });
    (presence_of(found), None)
}

fn presence_of(found: nekoterm_store::Result<bool>) -> Presence {
    match found {
        Ok(true) => Presence::Saved,
        // A vault that was never set up holds nothing, and there is nothing to unlock.
        Ok(false) | Err(nekoterm_store::Error::VaultNotInitialised) => Presence::NotSaved,
        Err(nekoterm_store::Error::VaultLocked) => Presence::VaultLocked,
        Err(_) => Presence::Unreadable,
    }
}

/// The stored settings, and whether something is stored that this version cannot read.
fn stored(s: &AppSettings) -> (ExternalSecretsSettings, bool) {
    let unreadable = s.extra.get(SETTING_KEY).is_some_and(|v| {
        v.as_str()
            .is_none_or(|j| ExternalSecretsSettings::parse(j).is_err())
    });
    (ExternalSecretsSettings::from_settings(s), unreadable)
}

/// Lay what was changed here (`mine` against `base`) over what is stored `now`, manager by
/// manager. `Err`: the managers changed in both places, differently.
fn merge(
    base: &ExternalSecretsSettings,
    mine: &ExternalSecretsSettings,
    now: &ExternalSecretsSettings,
) -> Result<ExternalSecretsSettings, Vec<&'static str>> {
    fn one<T: Clone + PartialEq>(
        (base, mine, now): (&T, &T, &T),
        name: &'static str,
        conflicts: &mut Vec<&'static str>,
    ) -> T {
        if mine == base {
            return now.clone();
        }
        if now != base && now != mine {
            conflicts.push(name);
        }
        mine.clone()
    }
    let mut conflicts = Vec::new();
    let c = &mut conflicts;
    let onepassword: OnePasswordSettings = one(
        (&base.onepassword, &mine.onepassword, &now.onepassword),
        "1Password",
        c,
    );
    let bitwarden: BitwardenSettings = one(
        (&base.bitwarden, &mine.bitwarden, &now.bitwarden),
        "Bitwarden",
        c,
    );
    let keepassxc: KeePassXcSettings = one(
        (&base.keepassxc, &mine.keepassxc, &now.keepassxc),
        "KeePassXC",
        c,
    );
    let hashicorp_vault: HashiCorpVaultSettings = one(
        (
            &base.hashicorp_vault,
            &mine.hashicorp_vault,
            &now.hashicorp_vault,
        ),
        "HashiCorp Vault",
        c,
    );
    let pass: PassSettings = one((&base.pass, &mine.pass, &now.pass), "pass", c);
    if !conflicts.is_empty() {
        return Err(conflicts);
    }
    Ok(ExternalSecretsSettings {
        onepassword,
        bitwarden,
        keepassxc,
        hashicorp_vault,
        pass,
        extra: now.extra.clone(),
    })
}

/// What a press of Save did.
struct Written {
    /// The settings now stored.
    settings: ExternalSecretsSettings,
    saved: Vec<ExternalToken>,
    failed: Vec<(ExternalToken, String)>,
    locked: bool,
    /// The saved Vault token is not for the address these settings name.
    other_server: bool,
}

fn vault_server(s: &ExternalSecretsSettings) -> Option<VaultServer> {
    VaultServer::new(&s.hashicorp_vault.url, &s.hashicorp_vault.namespace)
}

enum SaveFail {
    Changed(Vec<&'static str>),
    Store(String),
}

/// Write the settings, then each typed token. The Vault token goes with the address that was on
/// screen with it (`mine`). Blocks.
fn save_all(
    svc: &Services,
    base: &ExternalSecretsSettings,
    mine: &ExternalSecretsSettings,
    replace_unreadable: bool,
    tokens: Vec<(ExternalToken, SecretString)>,
) -> Result<Written, SaveFail> {
    let mut outcome: Result<ExternalSecretsSettings, SaveFail> =
        Err(SaveFail::Store("Nothing was written.".into()));
    svc.store()
        .update_settings(|s| {
            let (now, unreadable) = stored(s);
            if unreadable && !replace_unreadable {
                outcome = Err(SaveFail::Changed(vec!["The settings"]));
                return;
            }
            outcome = match merge(base, mine, &now) {
                Err(names) => Err(SaveFail::Changed(names)),
                Ok(m) => match m.to_json() {
                    Ok(json) => {
                        if unreadable || m != now {
                            s.extra.insert(SETTING_KEY.into(), json.into());
                        }
                        Ok(m)
                    }
                    Err(e) => Err(SaveFail::Store(describe_store_error(&e))),
                },
            };
        })
        .map_err(|e| SaveFail::Store(describe_store_error(&e)))?;
    let mut out = Written {
        settings: outcome?,
        saved: Vec::new(),
        failed: Vec::new(),
        locked: false,
        other_server: false,
    };
    let typed_for = vault_server(mine);
    for (token, value) in tokens {
        let written = match (token, &typed_for) {
            (ExternalToken::VaultToken, None) => {
                let why = "Enter the address of its server first.";
                out.failed.push((token, why.into()));
                continue;
            }
            (ExternalToken::VaultToken, Some(server)) => {
                with_secrets(svc, |ss| svc.store().save_vault_token(ss, server, &value))
            }
            _ => with_secrets(svc, |ss| {
                svc.store().save_ext_secret_token(ss, token, &value)
            }),
        };
        match written {
            Ok(()) => out.saved.push(token),
            Err(e) => {
                out.locked |= locked(&e);
                out.failed.push((token, describe_store_error(&e)));
            }
        }
    }
    // Only what this save may have changed is looked at: a save of something else asks the
    // secret store nothing.
    let (was, is) = (vault_server(base), vault_server(&out.settings));
    let on = |s: &ExternalSecretsSettings| s.hashicorp_vault.enabled;
    if on(&out.settings) && is.is_some() && (was != is || !on(base)) {
        out.other_server = with_secrets(svc, |ss| svc.store().saved_vault_server(ss))
            .is_ok_and(|saved| saved.is_some_and(|s| s != is));
    }
    Ok(out)
}

/// The configuration a Test uses: the values on screen, and a typed token instead of the saved
/// one.
fn test_config(
    svc: &Services,
    screen: &ExternalSecretsSettings,
    provider: ExternalProvider,
    typed: Option<Zeroizing<String>>,
) -> Result<core::Config, BridgeError> {
    let manager = bridge::manager(provider);
    let mut s = screen.clone();
    if typed.is_some() {
        // So that the saved token is not read.
        s.bitwarden.enabled = false;
        s.keepassxc.enabled = false;
        s.hashicorp_vault.enabled = false;
    }
    let json = s
        .to_json()
        .map_err(|e| BridgeError::Reference(describe_store_error(&e)))?;
    let mut app = AppSettings::default();
    app.extra.insert(SETTING_KEY.into(), json.into());
    let mut c = bridge::config_for(svc, &app, manager)?;
    if let Some(t) = typed {
        match provider {
            ExternalProvider::Bitwarden => {
                c.bitwarden.enabled = screen.bitwarden.enabled;
                c.bitwarden.session = Some(t);
            }
            ExternalProvider::KeePassXc => {
                c.keepassxc.enabled = screen.keepassxc.enabled;
                c.keepassxc.password = Some(t);
            }
            ExternalProvider::HashiCorpVault => {
                c.hashicorp.enabled = screen.hashicorp_vault.enabled;
                c.hashicorp.token = Some(t);
            }
            ExternalProvider::OnePassword | ExternalProvider::UnixPass => {}
        }
    }
    Ok(c)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeState {
    Running,
    Ok(String),
    Failed(String),
    Locked,
}

struct Probe {
    provider: ExternalProvider,
    state: ProbeState,
    generation: u64,
}

struct TokenRow {
    token: ExternalToken,
    input: Entity<TextField>,
    presence: Presence,
    /// The server a saved Vault token is for (`None`: it does not say, or nothing is known).
    server: Option<VaultServer>,
    /// A lock of the vault cleared what was typed here, and nothing was typed or saved since.
    cleared: bool,
}

pub struct PasswordManagersDialog {
    /// What was stored when the window opened, or by its last save.
    base: ExternalSecretsSettings,
    unreadable: bool,
    /// The switches and choices on screen (the text is in the fields).
    form: ExternalSecretsSettings,
    op_account: Entity<TextField>,
    kp_database: Entity<TextField>,
    kp_key_file: Entity<TextField>,
    vault_url: Entity<TextField>,
    vault_namespace: Entity<TextField>,
    pass_store: Entity<TextField>,
    tokens: Vec<TokenRow>,
    probes: Vec<Probe>,
    probe_checks: crate::bg_image::Latest,
    presence_checks: crate::bg_image::Latest,
    error: Option<String>,
    /// The stored settings moved under this window: offer to read them again.
    offer_reload: bool,
    saving: bool,
    token_busy: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for PasswordManagersDialog {}

impl Focusable for PasswordManagersDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PasswordManagersDialog {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (base, unreadable) = stored(&crate::app::settings(cx));
        let mut subs = Vec::new();
        let mut field = |id: &'static str,
                         of: ExternalProvider,
                         placeholder: &'static str,
                         masked: bool,
                         cx: &mut Context<Self>| {
            let f = cx.new(|cx| {
                let f = TextField::new(id, cx).placeholder(placeholder);
                if masked { f.masked() } else { f }
            });
            subs.push(
                cx.subscribe(&f, move |this, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Changed => this.changed(of, cx),
                    FieldEvent::Submit => this.save(cx),
                    FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                }),
            );
            f
        };
        use ExternalProvider as P;
        let op_account = field(
            "pm-op-account",
            P::OnePassword,
            "Account (optional)",
            false,
            cx,
        );
        let kp_database = field(
            "pm-kp-database",
            P::KeePassXc,
            "Database file (.kdbx)",
            false,
            cx,
        );
        let kp_key_file = field(
            "pm-kp-keyfile",
            P::KeePassXc,
            "Key file (optional)",
            false,
            cx,
        );
        let vault_url = field(
            "pm-vault-url",
            P::HashiCorpVault,
            "https://vault.example.com:8200",
            false,
            cx,
        );
        let vault_namespace = field(
            "pm-vault-namespace",
            P::HashiCorpVault,
            "Namespace (optional)",
            false,
            cx,
        );
        let pass_store = field(
            "pm-pass-store",
            P::UnixPass,
            "Store folder (empty: ~/.password-store)",
            false,
            cx,
        );
        let tokens = [
            ("pm-bw-session", P::Bitwarden),
            ("pm-kp-password", P::KeePassXc),
            ("pm-vault-token", P::HashiCorpVault),
        ]
        .into_iter()
        .filter_map(|(id, p)| {
            let token = token_of(p)?;
            Some(TokenRow {
                token,
                input: field(id, p, token_name(token), true, cx),
                presence: Presence::Checking,
                server: None,
                cleared: false,
            })
        })
        .collect();
        let mut d = Self {
            form: base.clone(),
            base,
            unreadable,
            op_account,
            kp_database,
            kp_key_file,
            vault_url,
            vault_namespace,
            pass_store,
            tokens,
            probes: Vec::new(),
            probe_checks: Default::default(),
            presence_checks: Default::default(),
            error: None,
            offer_reload: false,
            saving: false,
            token_busy: false,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _subs: subs,
        };
        d.fill_fields(cx);
        d.refresh_presence(cx);
        d
    }

    fn fill_fields(&mut self, cx: &mut Context<Self>) {
        let s = &self.form;
        for (f, v) in [
            (&self.op_account, &s.onepassword.account),
            (&self.kp_database, &s.keepassxc.database),
            (&self.kp_key_file, &s.keepassxc.key_file),
            (&self.vault_url, &s.hashicorp_vault.url),
            (&self.vault_namespace, &s.hashicorp_vault.namespace),
            (&self.pass_store, &s.pass.store_dir),
        ] {
            f.update(cx, |f, cx| f.set_text(v, cx));
        }
    }

    /// The settings as they are on screen.
    fn screen(&self, cx: &App) -> ExternalSecretsSettings {
        let text = |f: &Entity<TextField>| f.read(cx).text().trim().to_string();
        let mut s = self.form.clone();
        s.onepassword.account = text(&self.op_account);
        s.keepassxc.database = text(&self.kp_database);
        s.keepassxc.key_file = text(&self.kp_key_file);
        s.hashicorp_vault.url = text(&self.vault_url);
        s.hashicorp_vault.namespace = text(&self.vault_namespace);
        s.pass.store_dir = text(&self.pass_store);
        s
    }

    /// Something of one manager changed: its test result no longer speaks for the screen.
    fn changed(&mut self, of: ExternalProvider, cx: &mut Context<Self>) {
        self.probes.retain(|p| p.provider != of);
        if let Some(t) = token_of(of).filter(|t| self.typed_token(*t, cx).is_some()) {
            self.forget_cleared(t);
        }
        if !self.offer_reload {
            self.error = None;
        }
        cx.notify();
    }

    fn forget_cleared(&mut self, token: ExternalToken) {
        if let Some(row) = self.tokens.iter_mut().find(|r| r.token == token) {
            row.cleared = false;
        }
    }

    /// The saved Vault token cannot be used with the address on screen.
    fn token_for_other_server(&self, row: &TokenRow, cx: &App) -> bool {
        row.token == ExternalToken::VaultToken
            && row.presence == Presence::Saved
            && vault_server(&self.screen(cx)).is_some_and(|s| row.server.as_ref() != Some(&s))
    }

    /// A typed token, as it would be saved (the database password keeps its outer spaces).
    fn typed_token(&self, token: ExternalToken, cx: &App) -> Option<Zeroizing<String>> {
        let row = self.tokens.iter().find(|r| r.token == token)?;
        let text = row.input.read(cx).text();
        let text = if token == ExternalToken::KeePassXcPassword {
            text
        } else {
            text.trim()
        };
        (!text.is_empty()).then(|| Zeroizing::new(text.to_string()))
    }

    pub fn vault_unlocked(&mut self, cx: &mut Context<Self>) {
        self.probes.retain(|p| p.state != ProbeState::Locked);
        self.refresh_presence(cx);
    }

    pub fn vault_locked(&mut self, cx: &mut Context<Self>) {
        for row in &mut self.tokens {
            row.cleared |= !row.input.read(cx).text().trim().is_empty();
            row.input.update(cx, |f, cx| f.clear(cx));
        }
        self.probes.clear();
        self.refresh_presence(cx);
    }

    pub fn storage_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_presence(cx);
    }

    fn refresh_presence(&mut self, cx: &mut Context<Self>) {
        let check = self.presence_checks.next();
        let tokens: Vec<ExternalToken> = self.tokens.iter().map(|r| r.token).collect();
        with_store(
            cx,
            move |svc| {
                tokens
                    .into_iter()
                    .map(|t| (t, presence(svc, t)))
                    .collect::<Vec<_>>()
            },
            move |this, found, cx| {
                if !this.presence_checks.is_current(check) {
                    return;
                }
                for (token, (p, server)) in found.unwrap_or_default() {
                    if let Some(row) = this.tokens.iter_mut().find(|r| r.token == token) {
                        (row.presence, row.server) = (p, server);
                    }
                }
                cx.notify();
            },
        );
    }

    fn remove_token(&mut self, token: ExternalToken, cx: &mut Context<Self>) {
        if self.token_busy || self.saving {
            return;
        }
        self.token_busy = true;
        // A check started before would put "saved" back.
        self.presence_checks.next();
        cx.notify();
        with_store(
            cx,
            move |svc| with_secrets(svc, |ss| svc.store().delete_ext_secret_token(ss, token)),
            move |this, r, cx| {
                this.token_busy = false;
                let name = token_name(token);
                match r {
                    Some(Ok(_)) => {
                        this.forget_cleared(token);
                        this.probes.retain(|p| token_of(p.provider) != Some(token));
                        cx.emit(AppRequest::SecretsMoved);
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            format!("{name} removed."),
                        ));
                    }
                    Some(Err(e)) if locked(&e) => cx.emit(AppRequest::Open(DialogKind::Unlock {
                        reason: format!("Unlock to remove the {name}."),
                    })),
                    Some(Err(e)) => this.error = Some(describe_store_error(&e)),
                    None => {}
                }
                this.refresh_presence(cx);
                cx.notify();
            },
        );
    }

    fn test(&mut self, provider: ExternalProvider, cx: &mut Context<Self>) {
        let screen = self.screen(cx);
        if !screen.is_enabled(provider) {
            return;
        }
        if let Err(e) = screen.validate() {
            self.error = Some(sentence(&e.to_string()));
            cx.notify();
            return;
        }
        let typed = token_of(provider).and_then(|t| self.typed_token(t, cx));
        let generation = self.probe_checks.next();
        self.probes.retain(|p| p.provider != provider);
        self.probes.push(Probe {
            provider,
            state: ProbeState::Running,
            generation,
        });
        cx.notify();
        with_store(
            cx,
            move |svc| match test_config(svc, &screen, provider, typed) {
                Ok(c) => match core::probe(bridge::manager(provider), &c) {
                    Ok(line) => ProbeState::Ok(line),
                    Err(e) => ProbeState::Failed(e.to_string()),
                },
                Err(BridgeError::VaultLocked) => ProbeState::Locked,
                Err(e) => ProbeState::Failed(e.to_string()),
            },
            move |this, state, cx| {
                if let Some(p) = this.probes.iter_mut().find(|p| p.generation == generation) {
                    p.state = state
                        .unwrap_or_else(|| ProbeState::Failed("The store is not open.".into()));
                    cx.notify();
                }
            },
        );
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || self.token_busy || self.offer_reload {
            return;
        }
        let screen = self.screen(cx);
        if let Err(e) = screen.validate() {
            self.error = Some(sentence(&e.to_string()));
            cx.notify();
            return;
        }
        let tokens: Vec<(ExternalToken, SecretString)> = self
            .tokens
            .iter()
            .filter_map(|r| {
                let v = self.typed_token(r.token, cx)?;
                Some((r.token, SecretString::new(v.as_str())))
            })
            .collect();
        let (base, unreadable) = (self.base.clone(), self.unreadable);
        self.saving = true;
        self.error = None;
        cx.notify();
        with_store(
            cx,
            move |svc| save_all(svc, &base, &screen, unreadable, tokens),
            |this, r, cx| {
                this.saving = false;
                this.saved(r, cx);
                cx.notify();
            },
        );
    }

    fn saved(&mut self, r: Option<Result<Written, SaveFail>>, cx: &mut Context<Self>) {
        let written = match r {
            Some(Ok(w)) => w,
            Some(Err(SaveFail::Changed(names))) => {
                self.offer_reload = true;
                self.error = Some(format!(
                    "{} changed elsewhere while this window was open. Nothing was saved. Reload shows what is stored now.",
                    names.join(", ")
                ));
                return;
            }
            Some(Err(SaveFail::Store(why))) => {
                self.error = Some(format!("Nothing was saved. {why}"));
                return;
            }
            None => {
                self.error = Some("The store is not open.".into());
                return;
            }
        };
        self.base = written.settings.clone();
        self.form = written.settings;
        self.unreadable = false;
        self.fill_fields(cx);
        for row in &mut self.tokens {
            if written.saved.contains(&row.token) {
                row.input.update(cx, |f, cx| f.clear(cx));
                row.cleared = false;
            }
        }
        // Typed, then cleared by a lock: the save did not have them.
        let cleared: Vec<ExternalToken> = self
            .tokens
            .iter()
            .filter(|r| {
                r.cleared
                    && ExternalProvider::ALL
                        .iter()
                        .any(|p| token_of(*p) == Some(r.token) && self.form.is_enabled(*p))
                    && !written.failed.iter().any(|(t, _)| *t == r.token)
            })
            .map(|r| r.token)
            .collect();
        if !written.saved.is_empty() {
            cx.emit(AppRequest::SecretsMoved);
        }
        self.refresh_presence(cx);
        if written.failed.is_empty() && cleared.is_empty() && !written.other_server {
            cx.emit(AppRequest::Toast(
                ToastLevel::Info,
                "Password manager settings saved (this computer only).".into(),
            ));
            cx.emit(AppRequest::CloseDialog);
            return;
        }
        let mut text = "The settings were saved.".to_string();
        for t in &written.saved {
            text.push_str(&format!(" The {} was saved.", token_name(*t)));
        }
        for (t, why) in &written.failed {
            text.push_str(&format!(" The {} was not saved: {why}", token_name(*t)));
            if !why.ends_with('.') {
                text.push('.');
            }
        }
        for t in &cleared {
            text.push_str(&format!(
                " The {} was not: the vault was locked, which cleared the field. Enter it again.",
                token_name(*t)
            ));
        }
        if written.other_server {
            text.push_str(&format!(" {}", bridge::OTHER_SERVER));
        }
        self.error = Some(text);
        if written.locked {
            cx.emit(AppRequest::Open(DialogKind::Unlock {
                reason: "Unlock to save the password manager token, then press Save again.".into(),
            }));
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let (base, unreadable) = stored(&crate::app::settings(cx));
        self.form = base.clone();
        self.base = base;
        self.unreadable = unreadable;
        self.probes.clear();
        self.offer_reload = false;
        self.error = None;
        self.fill_fields(cx);
        cx.notify();
    }

    fn browse(&mut self, into: Entity<TextField>, folder: bool, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.first()
            {
                let text = p.to_string_lossy().to_string();
                let _ = this.update(cx, |_, cx| {
                    into.update(cx, |f, cx| {
                        f.set_text(&text, cx);
                        cx.emit(FieldEvent::Changed);
                    });
                });
            }
        })
        .detach();
    }

    fn path_row(
        &self,
        id: &'static str,
        field: &Entity<TextField>,
        folder: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let into = field.clone();
        div()
            .hbox_center()
            .gap(px(6.0))
            .child(div().flex_1().min_w(px(0.0)).child(field.clone()))
            .child(
                Btn::secondary(id, "Browse...", p)
                    .on(cx.listener(move |this, _e, _w, cx| this.browse(into.clone(), folder, cx))),
            )
            .into_any_element()
    }

    fn switch(
        &self,
        of: ExternalProvider,
        on: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        checkbox(
            ElementId::Name(format!("pm-on-{}", of.scheme()).into()),
            format!("Use {} on this computer", of.label()),
            on,
            true,
            p,
            cx.listener(move |this, _e, _w, cx| {
                let f = &mut this.form;
                let v = match of {
                    ExternalProvider::OnePassword => &mut f.onepassword.enabled,
                    ExternalProvider::Bitwarden => &mut f.bitwarden.enabled,
                    ExternalProvider::KeePassXc => &mut f.keepassxc.enabled,
                    ExternalProvider::HashiCorpVault => &mut f.hashicorp_vault.enabled,
                    ExternalProvider::UnixPass => &mut f.pass.enabled,
                };
                *v = !*v;
                this.changed(of, cx);
            }),
        )
        .into_any_element()
    }

    fn token_row(&self, token: ExternalToken, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().vbox().gap(px(2.0));
        let Some(row) = self.tokens.iter().find(|r| r.token == token) else {
            return col.into_any_element();
        };
        col = col.child(
            div()
                .hbox_center()
                .gap(px(6.0))
                .child(div().flex_1().min_w(px(0.0)).child(row.input.clone()))
                .child(
                    Btn::secondary(
                        ElementId::Name(format!("pm-rm-{}", token.name()).into()),
                        "Remove",
                        p,
                    )
                    .enabled(!self.token_busy && row.presence == Presence::Saved)
                    .on(cx.listener(move |this, _e, _w, cx| this.remove_token(token, cx))),
                ),
        );
        if row.cleared {
            let note = "The vault was locked, so what was typed here was cleared. Enter it again.";
            col = col.child(message(note, p.warn));
        }
        let other = self.token_for_other_server(row, cx);
        let state = match row.presence {
            Presence::Saved if other => bridge::OTHER_SERVER,
            Presence::Checking => "Checking...",
            Presence::Saved => "Saved. Leave the field empty to keep it.",
            Presence::NotSaved => "Not saved.",
            Presence::VaultLocked => "The vault is locked.",
            Presence::Unreadable => "Could not read whether one is saved.",
        };
        col = col.child(caption(state.to_string(), p));
        if row.presence == Presence::VaultLocked {
            col = col.child(
                div().flex().child(
                    Btn::secondary(
                        ElementId::Name(format!("pm-unlock-{}", token.name()).into()),
                        "Unlock...",
                        p,
                    )
                    .on(cx.listener(|_this, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::Unlock {
                            reason: "Unlock to see or change the password manager tokens.".into(),
                        }));
                    })),
                ),
            );
        }
        col.into_any_element()
    }

    fn test_row(
        &self,
        of: ExternalProvider,
        on: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let probe = self.probes.iter().find(|x| x.provider == of);
        let running = probe.is_some_and(|x| x.state == ProbeState::Running);
        let mut col = div().vbox().gap(px(2.0)).child(
            div().flex().child(
                Btn::secondary(
                    ElementId::Name(format!("pm-test-{}", of.scheme()).into()),
                    if running { "Testing..." } else { "Test" },
                    p,
                )
                .enabled(on && !running)
                .on(cx.listener(move |this, _e, _w, cx| this.test(of, cx))),
            ),
        );
        match probe.map(|x| &x.state) {
            Some(ProbeState::Ok(line)) => col = col.child(message(line.clone(), p.ok)),
            Some(ProbeState::Failed(e)) => col = col.child(message(e.clone(), p.danger)),
            Some(ProbeState::Locked) => {
                col = col.child(message(
                    "The vault is locked, so the saved token could not be read.",
                    p.warn,
                ))
            }
            Some(ProbeState::Running) | None => {}
        }
        col.into_any_element()
    }

    fn section(&self, of: ExternalProvider, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        use ExternalProvider as P;
        let on = self.form.is_enabled(of);
        let help = match of {
            P::OnePassword => {
                "Needs the 1Password command line tool (op), signed in or linked to the desktop app."
            }
            P::Bitwarden => {
                "Needs the Bitwarden command line tool (bw), logged in. \"bw unlock\" prints the session key."
            }
            P::KeePassXc => "Needs keepassxc-cli and your database file.",
            P::HashiCorpVault => {
                "Needs a Vault server with a KV secrets engine (HTTPS; HTTP only on this computer)."
            }
            P::UnixPass => "Needs pass, and gpg able to unlock your key.",
        };
        let mut col = div()
            .vbox()
            .gap(px(6.0))
            .child(section_title(of.label(), p))
            .child(caption(help.to_string(), p))
            .child(self.switch(of, on, p, cx));
        match of {
            P::OnePassword => col = col.child(self.op_account.clone()),
            P::Bitwarden => {
                col = col
                    .child(self.token_row(ExternalToken::BitwardenSession, p, cx))
                    .child(checkbox(
                        "pm-bw-env",
                        "Use BW_SESSION from the environment when no session key is saved",
                        self.form.bitwarden.allow_env_session,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            let v = &mut this.form.bitwarden.allow_env_session;
                            *v = !*v;
                            this.changed(of, cx);
                        }),
                    ))
            }
            P::KeePassXc => {
                col = col
                    .child(self.path_row("pm-kp-db-browse", &self.kp_database, false, p, cx))
                    .child(self.path_row("pm-kp-key-browse", &self.kp_key_file, false, p, cx))
                    .child(self.token_row(ExternalToken::KeePassXcPassword, p, cx))
            }
            P::HashiCorpVault => {
                let kv = [(2u8, "KV version 2"), (1, "KV version 1")]
                    .into_iter()
                    .map(|(v, label)| {
                        segment(
                            ElementId::Name(format!("pm-kv-{v}").into()),
                            label,
                            self.form.hashicorp_vault.kv_version == v,
                            p,
                            cx.listener(move |this, _e, _w, cx| {
                                this.form.hashicorp_vault.kv_version = v;
                                this.changed(of, cx);
                            }),
                        )
                    })
                    .collect();
                col = col
                    .child(self.vault_url.clone())
                    .child(segmented("pm-kv", p, kv))
                    .child(self.vault_namespace.clone())
                    .child(self.token_row(ExternalToken::VaultToken, p, cx))
                    .child(checkbox(
                        "pm-vault-env",
                        "Use VAULT_TOKEN from the environment when no token is saved",
                        self.form.hashicorp_vault.allow_env_token,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            let v = &mut this.form.hashicorp_vault.allow_env_token;
                            *v = !*v;
                            this.changed(of, cx);
                        }),
                    ))
            }
            P::UnixPass => {
                col = col.child(self.path_row("pm-pass-browse", &self.pass_store, true, p, cx))
            }
        }
        col.child(self.test_row(of, on, p, cx)).into_any_element()
    }
}

fn caption(text: String, p: &Palette) -> gpui::Div {
    div()
        .text_size(px(T_CAPTION))
        .text_color(hsla(p.text_dim))
        .child(text)
}

fn sentence(s: &str) -> String {
    let mut s = s.to_string();
    if let Some(c) = s.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

impl Render for PasswordManagersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [
            &self.op_account,
            &self.kp_database,
            &self.kp_key_file,
            &self.vault_url,
            &self.vault_namespace,
            &self.pass_store,
        ]
        .into_iter()
        .chain(self.tokens.iter().map(|r| &r.input))
        {
            f.update(cx, |tf, _| tf.set_palette(p));
        }
        let mut content = div().vbox().gap(px(10.0)).pr(px(10.0)).child(
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child("A password manager is not used until you switch it on here. These settings and tokens stay on this computer: they are never exported or synced."),
        );
        if self.unreadable {
            content = content.child(message(
                "This version cannot read the stored password manager settings. Save replaces them.",
                p.warn,
            ));
        }
        for m in offered() {
            content = content.child(self.section(m, &p, cx));
        }
        let mut body = div().vbox().flex_1().min_h_0().gap(px(8.0)).child(
            scroll_container("password-managers-scroll", &self.scroll, &p)
                .flex_1()
                .min_h(px(160.0))
                .max_h(px(460.0))
                .child(content),
        );
        if let Some(err) = &self.error {
            body = body.child(message(err.clone(), p.danger));
        }
        if self.offer_reload {
            body = body.child(
                div().flex().child(
                    Btn::secondary("pm-reload", "Reload", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.reload(cx))),
                ),
            );
        }
        let footer = dialog_footer_centered()
            .child(
                Btn::secondary("pm-close", "Close", &p)
                    .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .child(
                Btn::primary(
                    "pm-save",
                    if self.saving { "Saving..." } else { "Save" },
                    &p,
                )
                .enabled(!self.saving && !self.token_busy && !self.offer_reload)
                .on(cx.listener(|this, _e, _w, cx| this.save(cx))),
            );
        dialog_root_close("password-managers-dialog", &self.focus, cx).child(modal_frame(
            &p,
            window,
            "Password managers",
            640.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use nekoterm_store::crypto::KdfParams;

    fn vault_services() -> Services {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        store
            .vault()
            .with_params(KdfParams::weak_for_tests())
            .init("correct horse battery")
            .expect("init");
        Services::new(store)
    }

    fn open<'a>(
        cx: &'a mut TestAppContext,
        svc: &Services,
    ) -> (Entity<PasswordManagersDialog>, &'a mut VisualTestContext) {
        let settings = std::sync::Arc::new(svc.store().settings().expect("settings"));
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(crate::app::SettingsGlobal(settings));
        });
        let (d, cx) = cx.add_window_view(PasswordManagersDialog::new);
        cx.run_until_parked();
        (d, cx)
    }

    fn now(svc: &Services) -> ExternalSecretsSettings {
        ExternalSecretsSettings::from_settings(&svc.store().settings().expect("settings"))
    }

    fn saved_token(svc: &Services, t: ExternalToken) -> Option<String> {
        let ss = svc.secret_store().expect("secrets");
        let key = svc.store().ext_secret_token_key(t).expect("key");
        let text = ss.get(&key).expect("get")?.expose().to_string();
        text.lines().last().map(str::to_string)
    }

    fn type_vault(
        d: &mut PasswordManagersDialog,
        token: &str,
        cx: &mut Context<PasswordManagersDialog>,
    ) {
        d.form.hashicorp_vault.enabled = true;
        d.vault_url
            .update(cx, |f, cx| f.set_text("https://vault.example.com", cx));
        d.tokens[2].input.update(cx, |f, cx| f.set_text(token, cx));
    }

    #[gpui::test]
    fn save_writes_the_settings_and_the_token_and_empty_keeps_it(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        d.update(cx, |d, cx| {
            assert_eq!(d.tokens[2].presence, Presence::NotSaved);
            type_vault(d, "  tok-1 ", cx);
            d.save(cx);
        });
        cx.run_until_parked();
        assert!(now(&svc).hashicorp_vault.enabled);
        assert_eq!(
            saved_token(&svc, ExternalToken::VaultToken).as_deref(),
            Some("tok-1")
        );
        d.update(cx, |d, cx| {
            assert!(d.tokens[2].input.read(cx).text().is_empty());
            assert_eq!(d.tokens[2].presence, Presence::Saved);
            d.form.onepassword.enabled = true;
            d.save(cx);
        });
        cx.run_until_parked();
        assert!(now(&svc).onepassword.enabled);
        assert_eq!(
            saved_token(&svc, ExternalToken::VaultToken).as_deref(),
            Some("tok-1")
        );
        d.update(cx, |d, cx| d.remove_token(ExternalToken::VaultToken, cx));
        cx.run_until_parked();
        assert_eq!(saved_token(&svc, ExternalToken::VaultToken), None);
    }

    #[gpui::test]
    fn a_token_that_cannot_be_saved_is_named_with_what_was_saved(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        d.update(cx, |d, cx| type_vault(d, "tok", cx));
        svc.store().vault().lock();
        d.update(cx, |d, cx| d.save(cx));
        cx.run_until_parked();
        assert!(now(&svc).hashicorp_vault.enabled, "the settings are saved");
        d.read_with(cx, |d, cx| {
            let e = d.error.clone().expect("message");
            assert!(e.starts_with("The settings were saved."), "{e}");
            assert!(e.contains("The Vault token was not saved"), "{e}");
            assert!(!e.contains("tok "), "{e}");
            assert_eq!(
                d.tokens[2].input.read(cx).text(),
                "tok",
                "kept to try again"
            );
        });
        d.update(cx, |d, cx| d.vault_locked(cx));
        cx.run_until_parked();
        d.read_with(cx, |d, cx| {
            assert!(d.tokens.iter().all(|r| r.input.read(cx).text().is_empty()));
            assert_eq!(d.tokens[2].presence, Presence::VaultLocked);
        });
    }

    #[gpui::test]
    fn a_setting_changed_elsewhere_is_not_overwritten(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        let mut other = ExternalSecretsSettings::default();
        other.hashicorp_vault.url = "https://other.example.com".into();
        other.pass.enabled = true;
        let json = other.to_json().expect("json");
        svc.store()
            .update_settings(|s| {
                s.extra.insert(SETTING_KEY.into(), json.into());
            })
            .expect("settings");
        d.update(cx, |d, cx| {
            type_vault(d, "tok", cx);
            d.save(cx);
        });
        cx.run_until_parked();
        assert_eq!(now(&svc), other, "nothing was written");
        assert_eq!(saved_token(&svc, ExternalToken::VaultToken), None);
        d.read_with(cx, |d, _| {
            assert!(d.offer_reload);
            assert!(
                d.error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("HashiCorp Vault changed"))
            );
        });
    }

    /// A server on this computer that counts the connections it gets.
    fn listener() -> (String, std::net::TcpListener) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        l.set_nonblocking(true).expect("nonblocking");
        (format!("http://{}", l.local_addr().expect("addr")), l)
    }

    #[gpui::test]
    fn a_saved_vault_token_never_goes_to_another_address(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        d.update(cx, |d, cx| {
            type_vault(d, "tok-secret", cx);
            d.save(cx);
        });
        cx.run_until_parked();
        let (url, server) = listener();
        // "Test" with an address that is not saved yet.
        d.update(cx, |d, cx| {
            d.vault_url.update(cx, |f, cx| f.set_text(&url, cx));
            d.test(ExternalProvider::HashiCorpVault, cx);
        });
        cx.run_until_parked();
        assert!(server.accept().is_err(), "nothing may reach this server");
        d.read_with(cx, |d, cx| {
            let ProbeState::Failed(e) = &d.probes[0].state else {
                panic!("{:?}", d.probes[0].state);
            };
            assert_eq!(
                e,
                "The saved Vault token is for another server. Enter the token for this one."
            );
            assert!(d.token_for_other_server(&d.tokens[2], cx));
        });
        // Saved, it says so, and a lookup does not use the token either.
        d.update(cx, |d, cx| d.save(cx));
        cx.run_until_parked();
        d.read_with(cx, |d, _| {
            let e = d.error.as_deref().expect("message");
            assert!(e.contains("for another server"), "{e}");
        });
        let lookup = || {
            bridge::lookup(&svc, "vault://secret/a#b", &core::Cancel::new())
                .map(|_| ())
                .expect_err("refused")
        };
        assert_eq!(lookup(), BridgeError::OtherServer);
        assert!(server.accept().is_err());
        assert!(!format!("{:?}", lookup()).contains("tok-secret"));
        // Another namespace of the same server is another place too.
        d.update(cx, |d, cx| {
            type_vault(d, "", cx);
            d.vault_namespace.update(cx, |f, cx| f.set_text("team", cx));
            d.save(cx);
        });
        cx.run_until_parked();
        assert_eq!(lookup(), BridgeError::OtherServer);
    }

    #[gpui::test]
    fn a_token_without_an_address_is_not_saved(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        d.update(cx, |d, cx| {
            type_vault(d, "tok", cx);
            d.vault_url.update(cx, |f, cx| f.set_text("", cx));
            d.save(cx);
        });
        cx.run_until_parked();
        assert_eq!(saved_token(&svc, ExternalToken::VaultToken), None);
        d.read_with(cx, |d, cx| {
            assert!(d.error.as_deref().is_some_and(|e| e.contains("address")));
            assert_eq!(d.tokens[2].input.read(cx).text(), "tok");
        });
    }

    #[gpui::test]
    fn a_save_after_a_lock_cleared_the_token_says_it_is_missing(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        d.update(cx, |d, cx| type_vault(d, "tok", cx));
        svc.store().vault().lock();
        d.update(cx, |d, cx| d.vault_locked(cx));
        svc.store()
            .vault()
            .unlock("correct horse battery")
            .expect("unlock");
        d.update(cx, |d, cx| {
            d.vault_unlocked(cx);
            assert!(d.tokens[2].cleared && !d.tokens[0].cleared);
            d.save(cx);
        });
        cx.run_until_parked();
        assert!(now(&svc).hashicorp_vault.enabled);
        d.read_with(cx, |d, _| {
            let e = d.error.as_deref().expect("message");
            assert!(e.contains("The Vault token was not"), "{e}");
        });
        d.update(cx, |d, cx| {
            type_vault(d, "tok-2", cx);
            d.changed(ExternalProvider::HashiCorpVault, cx);
            assert!(!d.tokens[2].cleared);
            d.save(cx);
        });
        cx.run_until_parked();
        d.read_with(cx, |d, _| assert_eq!(d.error, None));
        assert_eq!(
            saved_token(&svc, ExternalToken::VaultToken).as_deref(),
            Some("tok-2")
        );
    }

    #[test]
    fn changes_to_different_managers_are_both_kept() {
        let base = ExternalSecretsSettings::default();
        let mut mine = base.clone();
        mine.onepassword.enabled = true;
        let mut theirs = base.clone();
        theirs.pass.enabled = true;
        let m = merge(&base, &mine, &theirs).expect("merge");
        assert!(m.onepassword.enabled && m.pass.enabled);
    }

    #[gpui::test]
    fn test_asks_nothing_of_a_manager_that_is_off(cx: &mut TestAppContext) {
        let svc = vault_services();
        let (d, cx) = open(cx, &svc);
        d.update(cx, |d, cx| d.test(ExternalProvider::HashiCorpVault, cx));
        cx.run_until_parked();
        d.read_with(cx, |d, _| assert!(d.probes.is_empty()));
        // On, with no address: the probe's own words.
        d.update(cx, |d, cx| {
            d.form.hashicorp_vault.enabled = true;
            d.test(ExternalProvider::HashiCorpVault, cx);
        });
        cx.run_until_parked();
        d.read_with(cx, |d, _| {
            assert!(
                matches!(&d.probes[0].state, ProbeState::Failed(e) if e.contains("address")),
                "{:?}",
                d.probes[0].state
            );
        });
        d.update(cx, |d, cx| d.changed(ExternalProvider::HashiCorpVault, cx));
        d.read_with(cx, |d, _| {
            assert!(d.probes.is_empty(), "stale after a change")
        });
    }

    #[test]
    fn pass_is_offered_where_it_works() {
        assert_eq!(offered().contains(&ExternalProvider::UnixPass), cfg!(unix));
    }

    #[test]
    fn presence_says_only_what_is_known() {
        use nekoterm_store::Error;
        assert_eq!(
            presence_of(Err(Error::VaultNotInitialised)),
            Presence::NotSaved
        );
        assert_eq!(presence_of(Err(Error::VaultLocked)), Presence::VaultLocked);
        assert_eq!(
            presence_of(Err(Error::BackendChanged)),
            Presence::Unreadable
        );
    }
}
