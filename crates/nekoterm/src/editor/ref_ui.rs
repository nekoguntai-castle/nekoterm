//! Password managers in the editor: the choice between NekoTerm and a manager for
//! each password row, its fields, "Test lookup", what a Save approves, and what "Test connection"
//! takes from a manager. The fields' model is `ref_form`.

use super::{BookmarkEditor, Saved, eid, form, ref_form as form_ref};
use crate::app::{AppRequest, DialogKind, Services, bg_in};
use crate::connect::ConnectPlan;
use crate::connect::prompter::{SavedSecrets, SecretSet};
use crate::ext_secrets_bridge::{self as bridge, BridgeError};
use crate::ext_secrets_dest::{ApprovalTarget, approval_targets};
use crate::password_managers_ui::offered;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::hsla;
use crate::ui::text_field::TextField;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, checkbox, message, segment, segmented};
use form::{Fold, Kind, RefForm, field_id};
use gpui::{
    AnyElement, ClickEvent, Context, Entity, IntoElement, ParentElement, Styled, Window, div, px,
};
use nekoterm_core::ext_secrets::Cancel;
use nekoterm_core::ssh::Secret;
use nekoterm_store::lease::LockToken;
use nekoterm_store::secrets::slots;
use nekoterm_store::{Bookmark, ExternalProvider, ExternalRef, ExternalSecretsSettings, Store};
use std::collections::{HashMap, HashSet};

/// A lookup that stops when this is dropped (the editor closes, a newer test starts).
pub(super) struct CancelOnDrop(pub Cancel);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LookupState {
    Running,
    /// Nothing about the value is kept, not even its length.
    Found,
    Failed(String),
    Locked,
}

/// One "Test lookup": what it asked for, so a result is only shown for what is on screen.
pub(super) struct LookupTest {
    pub reference: String,
    pub state: LookupState,
    generation: u64,
    _cancel: CancelOnDrop,
}

/// What a slot's password is called in messages.
fn slot_words(slot: &str) -> &'static str {
    if slot == slots::PASSWORD {
        "Password"
    } else if slot == slots::PASSPHRASE {
        "Key passphrase"
    } else if slot == slots::PROXY_PASSWORD {
        "Proxy password"
    } else if slot.ends_with(".passphrase") {
        "Jump host key passphrase"
    } else {
        "Jump host password"
    }
}

/// Approve the references the user saw and pressed Save on: those of `saved` (the bookmark as
/// written) that are, for the same destination, in `mine` (the form as it was shown) and in a
/// row that was on screen. Anything the merge took from the stored bookmark is not approved.
/// False when a record could not be written: the connection will ask then.
pub(super) fn approve_shown(
    mine: &Bookmark,
    saved: &Bookmark,
    shown: &[String],
    approve: &dyn Fn(&ApprovalTarget) -> bool,
) -> bool {
    let seen = approval_targets(mine, None);
    let mut all = true;
    for t in approval_targets(saved, None) {
        let on_screen = shown.contains(&t.slot)
            && seen.contains(&t)
            && ExternalRef::parse(&t.reference).is_ok();
        // Every one is tried, also after one failed.
        if on_screen && !approve(&t) {
            all = false;
        }
    }
    all
}

/// What a connection test takes from password managers instead of saved passwords.
#[derive(Default)]
pub(super) struct External {
    passwords: HashSet<usize>,
    passphrases: HashSet<usize>,
    proxy: bool,
    values: SecretSet,
}

impl External {
    pub fn is_empty(&self) -> bool {
        self.passwords.is_empty() && self.passphrases.is_empty() && !self.proxy
    }

    /// Put the looked-up values in place of the saved ones, under a lease on `token`: a lock of
    /// the vault drops them like the others.
    pub fn apply(
        self,
        mut saved: SavedSecrets,
        plan: &ConnectPlan,
        store: &Store,
        token: LockToken,
    ) -> SavedSecrets {
        let mut set = SecretSet::default();
        for hop in &plan.hops {
            let pw = if self.passwords.contains(&hop.index) {
                self.values.passwords.get(&hop.index).cloned()
            } else {
                saved.password(hop.index)
            };
            if let Some(v) = pw {
                set.passwords.insert(hop.index, v);
            }
            let pp = if self.passphrases.contains(&hop.index) {
                self.values.passphrases.get(&hop.index).cloned()
            } else {
                saved.passphrase(hop.index)
            };
            if let Some(v) = pp {
                set.passphrases.insert(hop.index, v);
            }
        }
        set.proxy_password = if self.proxy {
            self.values.proxy_password.clone()
        } else {
            saved.proxy_password()
        };
        saved.release();
        SavedSecrets::from_lease(store.lease(token, set))
    }
}

/// Why a test was not run, and whether unlocking the vault would help.
pub(super) struct Refusal {
    pub why: String,
    pub locked: bool,
}

/// Look up what the plan's hops take from password managers. The references of `b` (the unsaved
/// form) are approved by the press of the button, for this test only; those of a saved bookmark
/// used as a jump host need their own approval. Nothing is recorded. A lookup that fails stops
/// the test: a password saved in NekoTerm is never used in its place. Blocks.
pub(super) fn external_for_test(
    svc: &Services,
    b: &Bookmark,
    all: &HashMap<String, Bookmark>,
    plan: &ConnectPlan,
    cancel: &Cancel,
) -> Result<External, Refusal> {
    let mut out = External::default();
    let fetch = |owner: &Bookmark,
                 slot: &str,
                 label: &str,
                 dest: Option<&nekoterm_store::Destination>|
     -> Result<Option<Secret>, Refusal> {
        let Some(reference) = owner.external_refs.get(slot) else {
            return Ok(None);
        };
        let refuse = |why: String, locked| Refusal {
            why: format!("{label}, {}: {why}", slot_words(slot).to_lowercase()),
            locked,
        };
        if owner.id != b.id {
            let approved = approval_targets(owner, dest)
                .iter()
                .find(|t| t.slot == slot)
                .is_some_and(|t| bridge::is_approved(svc, &owner.id, slot, reference, &t.dest));
            if !approved {
                return Err(refuse(
                    "its password manager entry is not approved yet. Open that bookmark and press Save.".into(),
                    false,
                ));
            }
        }
        match bridge::lookup_in_turn(svc, reference, cancel) {
            Ok(v) => Ok(Some(Secret::new(v.as_str()))),
            Err(e) => {
                let locked = e == BridgeError::VaultLocked;
                Err(refuse(e.to_string(), locked))
            }
        }
    };
    let owner_of = |id: &str| {
        if id == b.id { Some(b) } else { all.get(id) }
    };
    for hop in &plan.hops {
        let Some(owner) = owner_of(&hop.owner) else {
            continue;
        };
        let (pw, pp) = match &hop.inline_id {
            Some(id) => (slots::hop_password(id), slots::hop_passphrase(id)),
            None => (slots::PASSWORD.to_string(), slots::PASSPHRASE.to_string()),
        };
        if let Some(v) = fetch(owner, &pw, &hop.label, hop.dest.as_ref())? {
            out.passwords.insert(hop.index);
            out.values.passwords.insert(hop.index, v);
        }
        if let Some(v) = fetch(owner, &pp, &hop.label, hop.dest.as_ref())? {
            out.passphrases.insert(hop.index);
            out.values.passphrases.insert(hop.index, v);
        }
    }
    if matches!(
        plan.options.proxy,
        Some(
            nekoterm_core::ssh::Proxy::Socks5 { .. }
                | nekoterm_core::ssh::Proxy::HttpConnect { .. }
        )
    ) && let Some(owner) = owner_of(plan.proxy_owner.as_deref().unwrap_or(&b.id))
        && let Some(v) = fetch(owner, slots::PROXY_PASSWORD, "the proxy", None)?
    {
        out.proxy = true;
        out.values.proxy_password = Some(v);
    }
    Ok(out)
}

impl BookmarkEditor {
    /// Whether the slot's row takes its password from a password manager.
    pub(super) fn has_ref(&self, slot: &str) -> bool {
        self.m.refs.contains_key(slot)
    }

    /// The slots whose reference is on screen: what a Save may approve.
    pub(super) fn shown_ref_slots(&self) -> Vec<String> {
        let rows = self.shown_secret_rows();
        let advanced = self.folds.contains(&Fold::Advanced);
        let jumps = advanced && self.folds.contains(&Fold::Jumps);
        self.m
            .ref_slots()
            .into_iter()
            .filter(|s| self.has_ref(s))
            .filter(|s| {
                if s == slots::PASSWORD {
                    match self.m.kind {
                        Kind::Ssh => rows.contains(&"password"),
                        Kind::Telnet => self.m.st.login,
                        _ => true,
                    }
                } else if s == slots::PASSPHRASE {
                    rows.contains(&"passphrase")
                } else if s == slots::PROXY_PASSWORD {
                    advanced
                } else {
                    jumps
                }
            })
            .collect()
    }

    /// Open the sections that hold references not on screen. True when there were some that a
    /// test would send somewhere the user has not seen.
    pub(super) fn reveal_unseen_refs(&mut self) -> bool {
        let shown = self.shown_ref_slots();
        let unseen: Vec<String> = self
            .m
            .ref_slots()
            .into_iter()
            .filter(|s| self.has_ref(s) && !shown.contains(s))
            .collect();
        for s in &unseen {
            if s == slots::PROXY_PASSWORD {
                self.folds.insert(Fold::Advanced);
            } else if s.starts_with("hop.") {
                self.folds.insert(Fold::Advanced);
                self.folds.insert(Fold::Jumps);
            }
        }
        !unseen.is_empty()
    }

    /// The typed-password field of a slot, if it has one.
    fn typed_field(&self, slot: &str) -> Option<Entity<TextField>> {
        match slot {
            s if s == slots::PASSWORD => Some(self.password.clone()),
            s if s == slots::PASSPHRASE => Some(self.passphrase.clone()),
            s if s == slots::PROXY_PASSWORD => Some(self.proxy_password.clone()),
            s => s
                .strip_prefix("hop.")
                .and_then(|r| r.strip_suffix(".password"))
                .and_then(|id| self.hop_pw.get(id).cloned()),
        }
    }

    /// Choose where a slot's password comes from (`None`: saved in NekoTerm).
    pub(super) fn set_ref(
        &mut self,
        slot: &str,
        r: Option<RefForm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if r.is_some()
            && let Some(f) = self.typed_field(slot)
            && !f.read(cx).text().is_empty()
        {
            f.update(cx, |f, cx| f.clear(cx));
            cx.emit(AppRequest::Toast(
                ToastLevel::Info,
                "The typed password was cleared: this row now takes it from a password manager."
                    .into(),
            ));
        }
        self.lookups.remove(slot);
        let slot = slot.to_string();
        self.mutate(window, cx, move |m, _| match r {
            Some(r) => {
                m.refs.insert(slot, r);
            }
            None => {
                m.refs.remove(&slot);
            }
        });
        self.on_changed(cx);
    }

    fn default_provider(&self, cx: &gpui::App) -> ExternalProvider {
        let s = ExternalSecretsSettings::from_settings(&crate::app::settings(cx));
        offered()
            .into_iter()
            .find(|p| s.is_enabled(*p))
            .unwrap_or(ExternalProvider::OnePassword)
    }

    /// "Paste a reference": fill the fields from the clipboard.
    pub(super) fn paste_reference(
        &mut self,
        slot: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .unwrap_or_default();
        match RefForm::from_paste(&text) {
            Ok(r) => {
                self.paste_error = None;
                self.set_ref(slot, Some(r), window, cx);
            }
            Err(why) => {
                // The words never repeat the clipboard.
                self.paste_error = Some((slot.to_string(), format!("Nothing was pasted: {why}.")));
                cx.notify();
            }
        }
    }

    /// "Test lookup": ask the manager for the entry on screen and report only whether it came.
    pub(super) fn test_lookup(&mut self, slot: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.sync(cx);
        let Some(r) = self.m.refs.get(slot) else {
            return;
        };
        let reference = match r.reference() {
            Ok(r) => r,
            Err((i, _)) => {
                self.mark_touched(&field_id(slot, i));
                self.on_changed(cx);
                return;
            }
        };
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        let generation = self.lookup_checks.next();
        let cancel = Cancel::new();
        self.lookups.insert(
            slot.to_string(),
            LookupTest {
                reference: reference.clone(),
                state: LookupState::Running,
                generation,
                _cancel: CancelOnDrop(cancel.clone()),
            },
        );
        cx.notify();
        let slot = slot.to_string();
        bg_in(
            window,
            cx,
            // The value is dropped (and wiped) here: it never reaches the window.
            move || match bridge::lookup_in_turn(&svc, &reference, &cancel) {
                Ok(_) => LookupState::Found,
                Err(BridgeError::VaultLocked) => LookupState::Locked,
                Err(e) => LookupState::Failed(e.to_string()),
            },
            move |this, state, _window, cx| {
                if let Some(t) = this.lookups.get_mut(&slot)
                    && t.generation == generation
                {
                    t.state = state;
                    cx.notify();
                }
            },
        );
    }

    /// Under a password field: take the password from a manager instead. Below the field, so that
    /// Tab reaches the field first, as in a form without managers.
    pub(super) fn use_manager_button(&self, slot: &str, cx: &mut Context<Self>) -> AnyElement {
        let s = slot.to_string();
        div()
            .flex()
            .child(
                Btn::secondary(
                    eid(format!("src-manager-{slot}")),
                    "From a password manager...",
                    &self.palette,
                )
                .on(cx.listener(move |this, _e, window, cx| {
                    if this.has_ref(&s) {
                        return;
                    }
                    let form = RefForm::new(this.default_provider(cx));
                    let first = form.fields().first().map(|(i, _, _)| field_id(&s, *i));
                    this.set_ref(&s, Some(form), window, cx);
                    // The button is gone: the keyboard goes on in the fields that replaced it.
                    if let Some(f) = first.and_then(|id| this.fields.get(&id)) {
                        f.read(cx).focus(window);
                    }
                })),
            )
            .into_any_element()
    }

    /// Under the fields of a manager: back to a password saved in NekoTerm.
    fn use_saved_button(&self, slot: &str, cx: &mut Context<Self>) -> AnyElement {
        let s = slot.to_string();
        Btn::secondary(
            eid(format!("src-saved-{slot}")),
            "Save it in NekoTerm instead",
            &self.palette,
        )
        .on(cx.listener(move |this, _e, window, cx| {
            if !this.has_ref(&s) {
                return;
            }
            this.set_ref(&s, None, window, cx);
            if let Some(f) = this.typed_field(&s) {
                f.read(cx).focus(window);
            }
        }))
        .into_any_element()
    }

    /// The manager picker, its fields and "Test lookup".
    pub(super) fn ref_panel(&self, slot: &str, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette;
        let mut col = div().vbox().gap(px(4.0));
        let Some(r) = self.m.refs.get(slot) else {
            return col.into_any_element();
        };
        let mut managers = offered();
        if !managers.contains(&r.provider) {
            managers.push(r.provider);
        }
        let segs = managers
            .into_iter()
            .map(|m| {
                let s = slot.to_string();
                let selected = m == r.provider;
                segment(
                    eid(format!("mgr-{slot}-{}", m.scheme())),
                    m.label(),
                    selected,
                    &p,
                    cx.listener(move |this, _e, window, cx| {
                        if this.m.refs.get(&s).is_some_and(|r| r.provider != m) {
                            this.set_ref(&s, Some(RefForm::new(m)), window, cx);
                        }
                    }),
                )
            })
            .collect();
        col = col.child(segmented(eid(format!("mgr-{slot}")), &p, segs));
        let settings = ExternalSecretsSettings::from_settings(&crate::app::settings(cx));
        if !settings.is_enabled(r.provider) {
            col = col
                .child(message(
                    format!("{} is off on this computer.", r.provider.label()),
                    p.warn,
                ))
                .child(div().flex().child(
                    Btn::secondary(eid(format!("open-pm-{slot}")), "Password managers...", &p).on(
                        cx.listener(|_this, _e, _w, cx| {
                            cx.emit(AppRequest::Open(DialogKind::PasswordManagers));
                        }),
                    ),
                ));
        }
        let readable = r
            .stored
            .as_deref()
            .is_none_or(|s| ExternalRef::parse(s).is_ok());
        if !readable {
            col = col.child(message(
                "This version cannot read the saved entry. It is kept as it is until you change a field.",
                p.warn,
            ));
        }
        if r.provider == ExternalProvider::Bitwarden {
            let segs = [
                ("Password", ""),
                ("Notes", form_ref::BW_NOTES),
                ("Custom field", form_ref::BW_CUSTOM),
            ]
            .into_iter()
            .map(|(label, value)| {
                let s = slot.to_string();
                segment(
                    eid(format!("bw-{slot}-{label}")),
                    label,
                    r.parts[1] == value,
                    &p,
                    cx.listener(move |this, _e, window, cx| {
                        let Some(mut next) = this.m.refs.get(&s).cloned() else {
                            return;
                        };
                        next.set(1, value);
                        this.set_ref(&s, Some(next), window, cx);
                    }),
                )
            })
            .collect();
            col = col.child(segmented(eid(format!("bw-{slot}")), &p, segs));
        }
        for (i, label, _) in r.fields() {
            col = col.child(
                div()
                    .flex_items_center()
                    .gap(px(6.0))
                    .child(div().w(px(90.0)).text_color(hsla(p.text_dim)).child(label))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(self.field(&field_id(slot, i))),
                    ),
            );
        }
        let test = self
            .lookups
            .get(slot)
            .filter(|t| r.reference().is_ok_and(|now| now == t.reference));
        let running = test.is_some_and(|t| t.state == LookupState::Running);
        let (paste, look) = (slot.to_string(), slot.to_string());
        col =
            col.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(
                        Btn::secondary(eid(format!("paste-{slot}")), "Paste a reference", &p).on(
                            cx.listener(move |this, _e, w, cx| this.paste_reference(&paste, w, cx)),
                        ),
                    )
                    .child(
                        Btn::secondary(
                            eid(format!("look-{slot}")),
                            if running { "Looking..." } else { "Test lookup" },
                            &p,
                        )
                        .enabled(!running)
                        .on(cx.listener(move |this, _e, w, cx| this.test_lookup(&look, w, cx))),
                    )
                    .child(self.use_saved_button(slot, cx)),
            );
        if let Some((s, why)) = &self.paste_error
            && s == slot
        {
            col = col.child(message(why.clone(), p.danger));
        }
        match test.map(|t| &t.state) {
            Some(LookupState::Found) => col = col.child(message("Found.", p.ok)),
            Some(LookupState::Failed(e)) => col = col.child(message(e.clone(), p.danger)),
            Some(LookupState::Locked) => {
                col = col
                    .child(message(
                        "The vault is locked, so the saved token could not be read.",
                        p.warn,
                    ))
                    .child(div().flex().child(
                        Btn::secondary(eid(format!("unlock-look-{slot}")), "Unlock...", &p).on(
                            cx.listener(|this, _e, _w, cx| {
                                this.unlock(super::VaultNeed::Unlock, cx)
                            }),
                        ),
                    ));
            }
            Some(LookupState::Running) | None => {}
        }
        col.into_any_element()
    }

    /// Under a row that takes its password from a manager while one is saved in NekoTerm too.
    pub(super) fn unused_saved(
        &self,
        slot: &str,
        saved: Saved,
        remove: bool,
        cx: &mut Context<Self>,
        toggle: impl Fn(&mut Self) + 'static,
    ) -> Option<gpui::Div> {
        let p = self.palette;
        if !matches!(saved, Saved::Yes | Saved::Elsewhere | Saved::Unverified) {
            return None;
        }
        Some(
            div()
                .vbox()
                .gap(px(2.0))
                .child(message(
                    "The password saved in NekoTerm is no longer used.",
                    p.warn,
                ))
                .child(checkbox(
                    eid(format!("rm-unused-{slot}")),
                    "Remove the saved one",
                    remove,
                    true,
                    &p,
                    cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                        toggle(this);
                        this.on_changed(cx);
                    }),
                )),
        )
    }
}
