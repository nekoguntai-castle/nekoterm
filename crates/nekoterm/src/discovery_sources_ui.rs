//! Dedicated modal for configuring opt-in cloud & inventory host discovery sources
//! (`DialogKind::DiscoverySources`): GCP, Azure, Ansible static inventories, Proxmox VE, and NetBox.
//!
//! Security & R3 invariants:
//! * Lives in its own dialog rather than adding typed fields to `settings_ui.rs`.
//! * All non-secret settings (`ui.discovery_*`) are machine-local (`portable = false`).
//! * Proxmox VE and NetBox API tokens are stored ONLY in the active secret backend
//!   (Vault / OS Keychain under `meta:discovery`) — never in `settings.json`, `AppSettings`,
//!   or long-lived UI state.

use crate::app::{AppRequest, DialogKind, Services, with_store};
use crate::dialogs::dialog_root_close;
use crate::host_discovery_ui as hd;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{dialog_footer_centered, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, checkbox, message, section_title};
use gpui::{
    App, AppContext, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    ParentElement, PathPromptOptions, Render, ScrollHandle, Styled, Subscription, Window, div, px,
};
use nekoterm_core::host_discovery::{ansible, azure, gcp, http, netbox, proxmox};
use nekoterm_store::SecretString;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenPresence {
    Checking,
    Saved,
    NotSaved,
    VaultLocked,
}

impl TokenPresence {
    fn label(self) -> &'static str {
        match self {
            TokenPresence::Checking => "Checking...",
            TokenPresence::Saved => "Token saved in Vault / Keychain",
            TokenPresence::NotSaved => "No token saved",
            TokenPresence::VaultLocked => "Vault is locked (unlock to view or change)",
        }
    }
}

fn is_vault_locked_err(e: &nekoterm_store::Error) -> bool {
    matches!(
        e,
        nekoterm_store::Error::VaultLocked | nekoterm_store::Error::VaultNotInitialised
    )
}

fn check_token_presence(svc: &Services, provider: &str) -> TokenPresence {
    let check_once = || {
        let secrets = svc.secret_store()?;
        let key = svc.store().discovery_token_key(provider)?;
        Ok::<bool, nekoterm_store::Error>(secrets.get(&key)?.is_some())
    };
    let res = match check_once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            check_once()
        }
        r => r,
    };
    match res {
        Ok(true) => TokenPresence::Saved,
        Ok(false) => TokenPresence::NotSaved,
        Err(e) if is_vault_locked_err(&e) => TokenPresence::VaultLocked,
        Err(_) => TokenPresence::NotSaved,
    }
}

fn save_token_with_retry(
    svc: &Services,
    provider: &str,
    secret: &SecretString,
) -> Result<(), nekoterm_store::Error> {
    let save_once = || {
        let secrets = svc.secret_store()?;
        svc.store()
            .save_discovery_token(&*secrets, provider, secret)
    };
    match save_once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            save_once()
        }
        r => r,
    }
}

fn delete_token_with_retry(svc: &Services, provider: &str) -> Result<bool, nekoterm_store::Error> {
    let del_once = || {
        let secrets = svc.secret_store()?;
        svc.store().delete_discovery_token(&*secrets, provider)
    };
    match del_once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            del_once()
        }
        r => r,
    }
}

pub struct DiscoverySourcesDialog {
    gcp_enabled: bool,
    gcp_project: Entity<TextField>,
    gcp_zone: Entity<TextField>,

    azure_enabled: bool,
    azure_subscription: Entity<TextField>,
    azure_rg: Entity<TextField>,

    ansible_enabled: bool,
    ansible_paths: Vec<String>,

    proxmox_enabled: bool,
    proxmox_url: Entity<TextField>,
    proxmox_token_input: Entity<TextField>,
    proxmox_token_state: TokenPresence,

    netbox_enabled: bool,
    netbox_url: Entity<TextField>,
    netbox_token_input: Entity<TextField>,
    netbox_token_state: TokenPresence,

    error: Option<String>,
    saving: bool,
    token_gen: u64,
    token_busy: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for DiscoverySourcesDialog {}

impl Focusable for DiscoverySourcesDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DiscoverySourcesDialog {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let s = crate::app::settings(cx);

        let gcp_project = cx.new(|cx| {
            let mut f = TextField::new("disc-gcp-project", cx)
                .placeholder("Optional GCP project ID (default from gcloud)");
            f.set_text(&hd::gcp_project(&s), cx);
            f
        });
        let gcp_zone = cx.new(|cx| {
            let mut f = TextField::new("disc-gcp-zone", cx)
                .placeholder("Optional zone (e.g. us-central1-a)");
            f.set_text(&hd::gcp_zone(&s), cx);
            f
        });
        let azure_subscription = cx.new(|cx| {
            let mut f = TextField::new("disc-azure-sub", cx)
                .placeholder("Optional subscription ID (default from az)");
            f.set_text(&hd::azure_subscription(&s), cx);
            f
        });
        let azure_rg = cx.new(|cx| {
            let mut f = TextField::new("disc-azure-rg", cx).placeholder("Optional resource group");
            f.set_text(&hd::azure_resource_group(&s), cx);
            f
        });
        let proxmox_url = cx.new(|cx| {
            let mut f =
                TextField::new("disc-proxmox-url", cx).placeholder("https://pve.example.com:8006");
            f.set_text(&hd::proxmox_url(&s), cx);
            f
        });
        let proxmox_token_input = cx.new(|cx| {
            TextField::new("disc-proxmox-token", cx)
                .masked()
                .placeholder("USER@REALM!TOKENID=SECRET (stored in Vault / Keychain)")
        });
        let netbox_url = cx.new(|cx| {
            let mut f =
                TextField::new("disc-netbox-url", cx).placeholder("https://netbox.example.com");
            f.set_text(&hd::netbox_url(&s), cx);
            f
        });
        let netbox_token_input = cx.new(|cx| {
            TextField::new("disc-netbox-token", cx)
                .masked()
                .placeholder("nbt_... or API token (stored in Vault / Keychain)")
        });

        let mut subs = Vec::new();
        for field in [
            &gcp_project,
            &gcp_zone,
            &azure_subscription,
            &azure_rg,
            &proxmox_url,
            &netbox_url,
        ] {
            subs.push(
                cx.subscribe(field, |this, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Changed => {
                        this.error = None;
                        cx.notify();
                    }
                    FieldEvent::Submit => this.save_settings(cx),
                    FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                }),
            );
        }
        subs.push(cx.subscribe(
            &proxmox_token_input,
            |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Submit => this.save_provider_token("proxmox", cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
            },
        ));
        subs.push(cx.subscribe(
            &netbox_token_input,
            |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Submit => this.save_provider_token("netbox", cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
            },
        ));

        let mut d = Self {
            gcp_enabled: hd::gcp_enabled(&s),
            gcp_project,
            gcp_zone,
            azure_enabled: hd::azure_enabled(&s),
            azure_subscription,
            azure_rg,
            ansible_enabled: hd::ansible_enabled(&s),
            ansible_paths: hd::ansible_paths(&s),
            proxmox_enabled: hd::proxmox_enabled(&s),
            proxmox_url,
            proxmox_token_input,
            proxmox_token_state: TokenPresence::Checking,
            netbox_enabled: hd::netbox_enabled(&s),
            netbox_url,
            netbox_token_input,
            netbox_token_state: TokenPresence::Checking,
            error: None,
            saving: false,
            token_gen: 0,
            token_busy: false,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _subs: subs,
        };
        d.refresh_token_states(cx);
        d
    }

    pub fn vault_unlocked(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_token_states(cx);
    }

    pub fn vault_locked(&mut self, cx: &mut Context<Self>) {
        self.proxmox_token_input
            .update(cx, |f, cx| f.set_text("", cx));
        self.netbox_token_input
            .update(cx, |f, cx| f.set_text("", cx));
        self.refresh_token_states(cx);
    }

    pub fn storage_changed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_token_states(cx);
    }

    fn refresh_token_states(&mut self, cx: &mut Context<Self>) {
        self.token_gen = self.token_gen.wrapping_add(1);
        let generation = self.token_gen;
        with_store(
            cx,
            |svc| {
                (
                    check_token_presence(svc, "proxmox"),
                    check_token_presence(svc, "netbox"),
                )
            },
            move |this, res, cx| {
                if this.token_gen != generation {
                    return;
                }
                if let Some((pve, nb)) = res {
                    this.proxmox_token_state = pve;
                    this.netbox_token_state = nb;
                    cx.notify();
                }
            },
        );
    }

    fn browse_ansible_files(&mut self, cx: &mut Context<Self>) {
        if self.ansible_paths.len() >= ansible::MAX_INVENTORY_FILES {
            self.error = Some(format!(
                "At most {} Ansible inventory files can be configured.",
                ansible::MAX_INVENTORY_FILES
            ));
            cx.notify();
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Select static Ansible inventory file(s)".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |d, cx| {
                    for p in paths {
                        if d.ansible_paths.len() >= ansible::MAX_INVENTORY_FILES {
                            break;
                        }
                        let s = p.to_string_lossy().to_string();
                        if !s.trim().is_empty() && !d.ansible_paths.contains(&s) {
                            d.ansible_paths.push(s);
                        }
                    }
                    d.error = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn save_provider_token(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        if self.token_busy {
            return;
        }
        let field = if provider == "proxmox" {
            &self.proxmox_token_input
        } else {
            &self.netbox_token_input
        };
        let raw = field.read(cx).text().to_string();
        let validated = if provider == "proxmox" {
            proxmox::validate_proxmox_token(&raw)
        } else {
            netbox::validate_netbox_token(&raw)
        };
        let token = match validated {
            Ok(t) => t,
            Err(err) => {
                self.error = Some(err);
                cx.notify();
                return;
            }
        };
        let secret = SecretString::new(token.as_str());
        let label = if provider == "proxmox" {
            "Proxmox VE"
        } else {
            "NetBox"
        };
        self.token_busy = true;
        self.token_gen = self.token_gen.wrapping_add(1);
        let generation = self.token_gen;
        cx.notify();
        with_store(
            cx,
            move |svc| save_token_with_retry(svc, provider, &secret),
            move |this, res, cx| {
                this.token_busy = false;
                if this.token_gen != generation {
                    cx.notify();
                    return;
                }
                match res {
                    Some(Ok(())) => {
                        if provider == "proxmox" {
                            this.proxmox_token_input
                                .update(cx, |f, cx| f.set_text("", cx));
                            this.proxmox_token_state = TokenPresence::Saved;
                        } else {
                            this.netbox_token_input
                                .update(cx, |f, cx| f.set_text("", cx));
                            this.netbox_token_state = TokenPresence::Saved;
                        }
                        this.error = None;
                        cx.emit(AppRequest::SecretsMoved);
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            format!("{label} API token saved."),
                        ));
                        cx.notify();
                    }
                    Some(Err(e)) if is_vault_locked_err(&e) => {
                        cx.emit(AppRequest::Open(DialogKind::Unlock {
                            reason: format!("Unlock to save the {label} API token."),
                        }));
                    }
                    Some(Err(e)) => {
                        this.error = Some(crate::app::describe_store_error(&e));
                        cx.notify();
                    }
                    None => {}
                }
            },
        );
    }

    fn remove_provider_token(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        if self.token_busy {
            return;
        }
        let label = if provider == "proxmox" {
            "Proxmox VE"
        } else {
            "NetBox"
        };
        self.token_busy = true;
        self.token_gen = self.token_gen.wrapping_add(1);
        let generation = self.token_gen;
        cx.notify();
        with_store(
            cx,
            move |svc| delete_token_with_retry(svc, provider),
            move |this, res, cx| {
                this.token_busy = false;
                if this.token_gen != generation {
                    cx.notify();
                    return;
                }
                match res {
                    Some(Ok(_)) => {
                        if provider == "proxmox" {
                            this.proxmox_token_state = TokenPresence::NotSaved;
                        } else {
                            this.netbox_token_state = TokenPresence::NotSaved;
                        }
                        this.error = None;
                        cx.emit(AppRequest::SecretsMoved);
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            format!("{label} API token removed."),
                        ));
                        cx.notify();
                    }
                    Some(Err(e)) if is_vault_locked_err(&e) => {
                        cx.emit(AppRequest::Open(DialogKind::Unlock {
                            reason: format!("Unlock to remove the {label} API token."),
                        }));
                    }
                    Some(Err(e)) => {
                        this.error = Some(crate::app::describe_store_error(&e));
                        cx.notify();
                    }
                    None => {}
                }
            },
        );
    }

    fn save_settings(&mut self, cx: &mut Context<Self>) {
        if self.saving || self.token_busy {
            return;
        }
        if !self.proxmox_token_input.read(cx).text().trim().is_empty()
            || !self.netbox_token_input.read(cx).text().trim().is_empty()
        {
            self.error = Some(
                "You have an unsaved API token typed above. Click 'Save token' first, or clear the token field before saving settings."
                    .into(),
            );
            cx.notify();
            return;
        }
        let gcp_project = self.gcp_project.read(cx).text().trim().to_string();
        let gcp_zone = self.gcp_zone.read(cx).text().trim().to_string();
        let azure_sub = self.azure_subscription.read(cx).text().trim().to_string();
        let azure_rg = self.azure_rg.read(cx).text().trim().to_string();
        let proxmox_url = self.proxmox_url.read(cx).text().trim().to_string();
        let netbox_url = self.netbox_url.read(cx).text().trim().to_string();

        if !gcp_project.is_empty() && !gcp::validate_gcp_project(&gcp_project) {
            self.error = Some("Invalid GCP project ID.".into());
            cx.notify();
            return;
        }
        if !gcp_zone.is_empty() && !gcp::validate_gcp_zone(&gcp_zone) {
            self.error = Some("Invalid GCP zone (use lowercase letters, digits, hyphens).".into());
            cx.notify();
            return;
        }
        if !azure_sub.is_empty() && !azure::validate_azure_subscription(&azure_sub) {
            self.error = Some("Invalid Azure subscription identifier.".into());
            cx.notify();
            return;
        }
        if !azure_rg.is_empty() && !azure::validate_azure_resource_group(&azure_rg) {
            self.error = Some("Invalid Azure resource group name.".into());
            cx.notify();
            return;
        }
        if !proxmox_url.is_empty()
            && let Err(e) = http::validate_endpoint_url(&proxmox_url)
        {
            self.error = Some(format!("Proxmox VE URL: {e}"));
            cx.notify();
            return;
        }
        if !netbox_url.is_empty()
            && let Err(e) = http::validate_endpoint_url(&netbox_url)
        {
            self.error = Some(format!("NetBox URL: {e}"));
            cx.notify();
            return;
        }

        let gcp_en = self.gcp_enabled;
        let az_en = self.azure_enabled;
        let ans_en = self.ansible_enabled;
        let ans_paths = self.ansible_paths.clone();
        let pve_en = self.proxmox_enabled;
        let nb_en = self.netbox_enabled;

        self.saving = true;
        self.error = None;
        cx.notify();

        with_store(
            cx,
            move |svc| {
                svc.store().update_settings(|s| {
                    hd::set_bool_key(s, hd::KEY_GCP, false, gcp_en);
                    hd::set_text_key(s, hd::KEY_GCP_PROJECT, &gcp_project);
                    hd::set_text_key(s, hd::KEY_GCP_ZONE, &gcp_zone);

                    hd::set_bool_key(s, hd::KEY_AZURE, false, az_en);
                    hd::set_text_key(s, hd::KEY_AZURE_SUBSCRIPTION, &azure_sub);
                    hd::set_text_key(s, hd::KEY_AZURE_RESOURCE_GROUP, &azure_rg);

                    hd::set_bool_key(s, hd::KEY_ANSIBLE, false, ans_en);
                    hd::set_string_list_key(s, hd::KEY_ANSIBLE_PATHS, &ans_paths);

                    hd::set_bool_key(s, hd::KEY_PROXMOX, false, pve_en);
                    hd::set_text_key(s, hd::KEY_PROXMOX_URL, &proxmox_url);

                    hd::set_bool_key(s, hd::KEY_NETBOX, false, nb_en);
                    hd::set_text_key(s, hd::KEY_NETBOX_URL, &netbox_url);
                })
            },
            |this, res, cx| {
                this.saving = false;
                match res {
                    Some(Ok(_)) => {
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            "Discovery source settings saved (this computer only).".into(),
                        ));
                        cx.emit(AppRequest::CloseDialog);
                    }
                    Some(Err(e)) => {
                        this.error = Some(crate::app::describe_store_error(&e));
                        cx.notify();
                    }
                    None => {
                        this.error = Some("Store is not available.".into());
                        cx.notify();
                    }
                }
            },
        );
    }
}

impl Render for DiscoverySourcesDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [
            &self.gcp_project,
            &self.gcp_zone,
            &self.azure_subscription,
            &self.azure_rg,
            &self.proxmox_url,
            &self.proxmox_token_input,
            &self.netbox_url,
            &self.netbox_token_input,
        ] {
            f.update(cx, |tf, _| tf.set_palette(p));
        }

        let mut ansible_list = div().vbox().gap(px(4.0));
        if self.ansible_paths.is_empty() {
            ansible_list = ansible_list.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("No inventory files added yet."),
            );
        } else {
            for (ix, path) in self.ansible_paths.iter().enumerate() {
                ansible_list = ansible_list.child(
                    div()
                        .hbox_center()
                        .gap(px(6.0))
                        .px(px(6.0))
                        .py(px(4.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(T_SMALL))
                                .child(display_text(path, 96)),
                        )
                        .child(
                            Btn::secondary(
                                ElementId::Name(format!("disc-ans-rm-{ix}").into()),
                                "Remove",
                                &p,
                            )
                            .on(cx.listener(
                                move |this, _e, _w, cx| {
                                    if ix < this.ansible_paths.len() {
                                        this.ansible_paths.remove(ix);
                                        cx.notify();
                                    }
                                },
                            )),
                        ),
                );
            }
        }

        let content = div()
            .vbox()
            .gap(px(10.0))
            .pr(px(10.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("All cloud and inventory providers below are opt-in and stored on this computer only. API tokens are kept in Vault / Keychain."),
            )
            // --- GCP ---
            .child(section_title("Google Cloud (GCP)", &p))
            .child(checkbox(
                "disc-gcp-en",
                "Discover GCP Compute Engine instances (opt-in)",
                self.gcp_enabled,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.gcp_enabled = !this.gcp_enabled;
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.gcp_project.clone()))
                    .child(div().flex_1().child(self.gcp_zone.clone())),
            )
            // --- Azure ---
            .child(section_title("Microsoft Azure", &p))
            .child(checkbox(
                "disc-azure-en",
                "Discover Azure virtual machines (opt-in)",
                self.azure_enabled,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.azure_enabled = !this.azure_enabled;
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.azure_subscription.clone()))
                    .child(div().flex_1().child(self.azure_rg.clone())),
            )
            // --- Ansible ---
            .child(section_title("Ansible static inventories", &p))
            .child(checkbox(
                "disc-ansible-en",
                "Read static INI / YAML Ansible inventory files (opt-in)",
                self.ansible_enabled,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.ansible_enabled = !this.ansible_enabled;
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Static INI and YAML files only (max 16 files, 2 MiB each); dynamic scripts (#!) are never executed."),
            )
            .child(ansible_list)
            .child(
                div().hbox().child(
                    Btn::secondary("disc-ans-add", "Add inventory file...", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.browse_ansible_files(cx))),
                ),
            )
            // --- Proxmox VE ---
            .child(section_title("Proxmox VE", &p))
            .child(checkbox(
                "disc-proxmox-en",
                "Discover Proxmox VE nodes and guests (opt-in)",
                self.proxmox_enabled,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.proxmox_enabled = !this.proxmox_enabled;
                    cx.notify();
                }),
            ))
            .child(self.proxmox_url.clone())
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.proxmox_token_input.clone()))
                    .child(
                        Btn::secondary("disc-pve-tok-save", "Save token", &p)
                            .enabled(!self.token_busy)
                            .on(cx.listener(|this, _e, _w, cx| {
                                this.save_provider_token("proxmox", cx);
                            })),
                    )
                    .child(
                        Btn::secondary("disc-pve-tok-rm", "Remove", &p)
                            .enabled(
                                !self.token_busy
                                    && self.proxmox_token_state == TokenPresence::Saved,
                            )
                            .on(cx.listener(|this, _e, _w, cx| {
                                this.remove_provider_token("proxmox", cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(self.proxmox_token_state.label()),
            )
            // --- NetBox ---
            .child(section_title("NetBox", &p))
            .child(checkbox(
                "disc-netbox-en",
                "Discover NetBox devices and VMs (opt-in)",
                self.netbox_enabled,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.netbox_enabled = !this.netbox_enabled;
                    cx.notify();
                }),
            ))
            .child(self.netbox_url.clone())
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.netbox_token_input.clone()))
                    .child(
                        Btn::secondary("disc-nb-tok-save", "Save token", &p)
                            .enabled(!self.token_busy)
                            .on(cx.listener(|this, _e, _w, cx| {
                                this.save_provider_token("netbox", cx);
                            })),
                    )
                    .child(
                        Btn::secondary("disc-nb-tok-rm", "Remove", &p)
                            .enabled(
                                !self.token_busy
                                    && self.netbox_token_state == TokenPresence::Saved,
                            )
                            .on(cx.listener(|this, _e, _w, cx| {
                                this.remove_provider_token("netbox", cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(self.netbox_token_state.label()),
            );

        let mut body = div().vbox().flex_1().min_h_0().gap(px(8.0)).child(
            scroll_container("discovery-sources-scroll", &self.scroll, &p)
                .flex_1()
                .min_h(px(160.0))
                .max_h(px(460.0))
                .child(content),
        );
        if let Some(err) = &self.error {
            body = body.child(message(err.clone(), p.danger));
        }

        let footer = dialog_footer_centered()
            .child(
                Btn::secondary("disc-src-close", "Close", &p)
                    .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .child(
                Btn::primary(
                    "disc-src-save",
                    if self.saving {
                        "Saving..."
                    } else {
                        "Save settings"
                    },
                    &p,
                )
                .enabled(!self.saving)
                .on(cx.listener(|this, _e, _w, cx| this.save_settings(cx))),
            );

        dialog_root_close("discovery-sources-dialog", &self.focus, cx).child(modal_frame(
            &p,
            window,
            "Cloud & inventory discovery sources",
            640.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn save_settings_refuses_silently_dropping_unsaved_api_token_and_vault_lock_clears_inputs(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(DiscoverySourcesDialog::new);
        let closes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let c_c = closes.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| {
                if matches!(req, AppRequest::CloseDialog) {
                    c_c.set(c_c.get() + 1);
                }
            })
            .detach();
        });

        dialog.update(cx, |d, cx| {
            d.proxmox_token_input
                .update(cx, |f, cx| f.set_text("root@pam!t=unsaved", cx));
            d.save_settings(cx);
            assert!(
                d.error
                    .as_deref()
                    .is_some_and(|e| e.contains("unsaved API token")),
                "expected unsaved-token warning, got {:?}",
                d.error
            );
        });
        cx.run_until_parked();
        assert_eq!(closes.get(), 0, "must not close and drop unsaved token");

        dialog.update(cx, |d, cx| {
            d.netbox_token_input
                .update(cx, |f, cx| f.set_text("nbt_secret", cx));
            d.vault_locked(cx);
            assert!(d.proxmox_token_input.read(cx).text().is_empty());
            assert!(d.netbox_token_input.read(cx).text().is_empty());
        });
    }
}
