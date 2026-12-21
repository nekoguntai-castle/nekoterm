//! Quick commands in the window: running one (palette, `run_quick_command` action, bound key).
//! The decisions are pure functions in `quick_run`; this file gathers the facts and acts.
//!
//! The command is read from the store by id at the moment of the run, never from a list kept in
//! memory, so a palette entry that is older than an edit runs the command as it is now, and one
//! whose command was deleted says so. Nothing here puts the command's text in a toast, a log
//! line or an error: it appears only in the confirmation dialog, whose job is to show it.

use super::*;
use crate::quick_review;
use crate::quick_run::{self, Decision, Facts, FinishFacts, Gate, Outcome};
use nekoterm_store::quick_commands::{
    check_resolved_text, has_line_break, has_placeholders, parse_placeholders,
    substitute_placeholders_bounded,
};
use nekoterm_store::{Error as StoreError, QuickCommand};
use std::collections::HashMap;

/// Why a command could not be read for a run.
enum Lookup {
    Gone,
    Failed(String),
}

fn lookup(
    svc: &Services,
    id: &str,
    approved: Option<&str>,
) -> Result<(QuickCommand, String), Lookup> {
    let store = svc.store();
    match store.get_quick_command(id) {
        Ok(mut q) => {
            let fp = q.fingerprint();
            // The user just looked at exactly this content and allowed it: that is the review.
            // Compare-and-set on what was shown, so an edit since then marks nothing.
            if approved == Some(fp.as_str())
                && !q.reviewed
                && let Ok(true) = store.mark_quick_command_reviewed(id, &fp)
            {
                q.reviewed = true;
            }
            let bound = svc.trust_key().quick_command_fingerprint(id, &fp);
            Ok((q, bound))
        }
        Err(StoreError::NotFound { .. }) => Err(Lookup::Gone),
        Err(e) => Err(Lookup::Failed(app::describe_store_error(&e))),
    }
}

impl Root {
    /// The token of the session running in pane `id` now (see `TerminalView::session_token`).
    pub(super) fn quick_session(&self, id: PaneId, cx: &gpui::App) -> u64 {
        self.ws
            .pane(id)
            .and_then(|p| p.view.terminal(cx))
            .map_or(0, |t| t.read(cx).session_token())
    }

    /// What state the pane is in for receiving a quick command.
    pub(super) fn quick_gate(&self, id: PaneId, cx: &gpui::App) -> Gate {
        let Some(p) = self.ws.pane(id) else {
            return Gate::NotAtTerminal;
        };
        if p.view.has_prompt(cx) {
            Gate::AppPrompt
        } else if p.view.is_observe(cx) {
            Gate::ObserveMode
        } else if !p.view.at_terminal(cx) {
            Gate::NotAtTerminal
        } else if p
            .view
            .terminal(cx)
            .is_some_and(|t| t.read(cx).input_hidden())
        {
            Gate::Hidden
        } else {
            Gate::Ready
        }
    }

    fn quick_gate_across_windows(&self, id: PaneId, cx: &gpui::App) -> Gate {
        if self.ws.pane(id).is_some() {
            self.quick_gate(id, cx)
        } else {
            crate::window_hub::quick_gate_any_excluding(Some(self.window_id), id, cx)
        }
    }

    /// The panes a run from `src` reaches: `src` alone, or, under broadcast, what a paste would
    /// reach (the broadcast receivers) minus receivers whose program asked for a hidden answer.
    /// Returns the panes (the source first) and how many receivers were left out for that.
    pub(super) fn quick_targets(
        &mut self,
        src: PaneId,
        cx: &mut Context<Self>,
    ) -> (Vec<PaneId>, usize) {
        self.broadcast_reconcile(true, cx);
        let targets = if self.ws.active_pane_id() == Some(src) {
            self.broadcast_targets(cx)
        } else {
            Vec::new()
        };
        if targets.len() < 2 || !targets.contains(&src) {
            return (vec![src], 0);
        }
        let mut go = vec![src];
        let mut skipped = 0;
        for id in self.broadcast_receivers(src, false, &targets, cx) {
            if self.quick_gate_across_windows(id, cx) == Gate::Ready {
                go.push(id);
            } else {
                skipped += 1;
            }
        }
        (go, skipped)
    }

    /// Run the quick command `id` in the active pane. `approved`: the fingerprint of content the
    /// user was just shown in a dialog that asked to run it (a bound key's first-run dialog).
    /// `unattended`: started by a key, so a question ignores Tab for a moment.
    pub(super) fn run_quick_command(
        &mut self,
        id: String,
        approved: Option<String>,
        unattended: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so the quick command was not run.".into(),
                cx,
            );
            return;
        };
        let Some(src) = self.ws.active_pane_id() else {
            self.toast(
                ToastLevel::Info,
                "There is no pane to send the quick command to.".into(),
                cx,
            );
            return;
        };
        let want = id.clone();
        let approved_for_job = approved.clone();
        app::bg_in(
            window,
            cx,
            move || lookup(&svc, &want, approved_for_job.as_deref()),
            move |root: &mut Root, r, window, cx| match r {
                Ok((q, _)) => root.decide_quick(q, id, src, approved, unattended, window, cx),
                Err(Lookup::Gone) => root.quick_command_gone(id, window, cx),
                Err(Lookup::Failed(e)) => root.toast(
                    ToastLevel::Error,
                    format!("Could not read the quick command: {e}"),
                    cx,
                ),
            },
        );
    }

    fn decide_quick(
        &mut self,
        q: QuickCommand,
        id: String,
        src: PaneId,
        approved: Option<String>,
        unattended: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ws.active_pane_id() != Some(src) {
            if let Some(m) = quick_run::answer_message(&q.name, quick_run::Answer::PaneChanged) {
                self.toast(ToastLevel::Info, m, cx);
            }
            return;
        }
        let (go, skipped) = self.quick_targets(src, cx);
        let fp = q.fingerprint();
        let session = self.quick_session(src, cx);
        let placeholders = parse_placeholders(&q.text);
        if !placeholders.is_empty() {
            if q.check().is_err() {
                self.toast(
                    ToastLevel::Info,
                    quick_run::refusal_message(&q.name, quick_run::Refusal::Damaged),
                    cx,
                );
                return;
            }
            if let Some(refusal) = quick_run::gate_refusal(self.quick_gate(src, cx)) {
                self.toast(
                    ToastLevel::Info,
                    quick_run::refusal_message(&q.name, refusal),
                    cx,
                );
                return;
            }
            let this = cx.entity();
            let name = q.name.clone();
            let reviewed = q.reviewed || approved.as_deref() == Some(fp.as_str());
            let spec = crate::quick_prompt::QuickPromptSpec {
                name: q.name.clone(),
                template_text: q.text.clone(),
                enter: q.enter,
                reviewed,
                panes: go.len(),
                skipped,
                unattended,
                placeholders,
                then: std::rc::Rc::new(move |resolved, window, cx| {
                    let (id, fp, name, go) = (id.clone(), fp.clone(), name.clone(), go.clone());
                    this.update(cx, |r, cx| {
                        r.finish_quick_command_inner(
                            id,
                            fp,
                            name,
                            src,
                            session,
                            go,
                            skipped,
                            Some(resolved),
                            false,
                            window,
                            cx,
                        )
                    })
                }),
            };
            self.open_dialog(DialogKind::QuickPrompt(spec), window, cx);
            return;
        }
        let resolved = match substitute_placeholders_bounded(&q.text, &HashMap::new()) {
            Ok(r) => r,
            Err(_) => {
                self.toast(
                    ToastLevel::Info,
                    quick_run::refusal_message(&q.name, quick_run::Refusal::Damaged),
                    cx,
                );
                return;
            }
        };
        let facts = Facts {
            gate: self.quick_gate(src, cx),
            others: go.len() - 1,
            has_break: has_line_break(&resolved),
            enter: q.enter,
            lines: quick_review::line_total(&resolved),
            chars: resolved.chars().count(),
            reviewed: q.reviewed,
            shown: approved.as_deref() == Some(fp.as_str()),
            damaged: q.check().is_err() || check_resolved_text(&resolved).is_err(),
        };
        let fw_hit = if (q.enter || facts.has_break)
            && crate::prod_shield::firewall_enabled(&self.settings)
            && self.any_pane_is_prod(&go, cx)
        {
            let custom = crate::prod_shield::custom_rules(&self.settings);
            crate::prod_shield::inspect_multiline(&resolved, &custom)
        } else {
            None
        };
        match quick_run::decide(&facts) {
            Decision::Refuse(r) => {
                self.toast(ToastLevel::Info, quick_run::refusal_message(&q.name, r), cx)
            }
            Decision::Send => match fw_hit {
                None => self.deliver_quick(&q.name, &resolved, q.enter, &go, skipped, window, cx),
                Some(hit) => {
                    let this = cx.entity();
                    let name = q.name.clone();
                    let mut details = vec![binding_trust::DetailLine {
                        label: "Prod Shield rule".into(),
                        text: crate::ui::display::display_text(&hit.detail, 200),
                        danger: true,
                    }];
                    details.extend(quick_run::detail_lines(&resolved, q.enter));
                    let spec = app::ConfirmSpec {
                        title: format!(
                            "PROD SHIELD: Run '{}'?",
                            crate::ui::display::display_text(&q.name, 60)
                        ),
                        message: format!(
                            "This quick command targets a Production pane and matched a destructive command rule ({}). Review every line before running.",
                            crate::ui::display::display_text(&hit.detail, 160)
                        ),
                        confirm_label: "Run anyway".into(),
                        cancel_label: None,
                        danger: true,
                        starts_on_confirm: false,
                        unattended,
                        quiet_period: false,
                        alt: None,
                        details,
                        require_phrase: None,
                        then: std::rc::Rc::new(move |window, cx| {
                            let (id, fp, name, go) =
                                (id.clone(), fp.clone(), name.clone(), go.clone());
                            this.update(cx, |r, cx| {
                                r.finish_quick_command(
                                    id, fp, name, src, session, go, skipped, true, window, cx,
                                )
                            })
                        }),
                    };
                    self.open_dialog(DialogKind::Confirm(spec), window, cx);
                }
            },
            Decision::Ask(question) => {
                // Whether the question below is the Prod Shield one: only then is the Prod
                // Shield question answered when "Run" is pressed.
                let firewall_asked = fw_hit.is_some();
                let this = cx.entity();
                let name = q.name.clone();
                let mut details = Vec::new();
                let (title, message, confirm_label, starts_on_confirm) = if let Some(hit) = fw_hit {
                    details.push(binding_trust::DetailLine {
                        label: "Prod Shield rule".into(),
                        text: crate::ui::display::display_text(&hit.detail, 200),
                        danger: true,
                    });
                    (
                        format!(
                            "PROD SHIELD: {}",
                            quick_run::question_title(&q.name, &question)
                        ),
                        format!(
                            "Destructive command detected on a Production pane ({}). {}",
                            crate::ui::display::display_text(&hit.detail, 160),
                            quick_run::question_message(&question)
                        ),
                        "Run anyway".into(),
                        false,
                    )
                } else {
                    (
                        quick_run::question_title(&q.name, &question),
                        quick_run::question_message(&question),
                        "Run".into(),
                        // The user's own command (multi-line, or to several panes): Enter runs it. A
                        // review of one never reviewed (imported) keeps Cancel first, and so does a
                        // question that came up without them (a shortcut run).
                        !question.review && !unattended,
                    )
                };
                details.extend(quick_run::detail_lines(&resolved, q.enter));
                let spec = app::ConfirmSpec {
                    title,
                    message,
                    confirm_label,
                    cancel_label: None,
                    danger: true,
                    starts_on_confirm,
                    unattended,
                    quiet_period: false,
                    alt: None,
                    details,
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        let (id, fp, name, go) = (id.clone(), fp.clone(), name.clone(), go.clone());
                        this.update(cx, |r, cx| {
                            r.finish_quick_command(
                                id,
                                fp,
                                name,
                                src,
                                session,
                                go,
                                skipped,
                                firewall_asked,
                                window,
                                cx,
                            )
                        })
                    }),
                };
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
            }
        }
    }

    /// The question was answered "Run". What was shown is sent only when it is still what the
    /// command says (`quick_run::answer_check`), to the pane it was about, which must still be
    /// ready, and under broadcast only to panes that were promised it and still receive. Answering
    /// "Run" is the review of the shown content. `firewall_asked`: the question was the Prod
    /// Shield one, so its answer covers the firewall; otherwise a pane that became Production
    /// while the question was open is checked once the answer is in.
    #[allow(clippy::too_many_arguments)]
    fn finish_quick_command(
        &mut self,
        id: String,
        shown: String,
        name: String,
        src: PaneId,
        session: u64,
        planned: Vec<PaneId>,
        skipped: usize,
        firewall_asked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_quick_command_inner(
            id,
            shown,
            name,
            src,
            session,
            planned,
            skipped,
            None,
            firewall_asked,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_quick_command_inner(
        &mut self,
        id: String,
        shown: String,
        name: String,
        src: PaneId,
        session: u64,
        planned: Vec<PaneId>,
        skipped: usize,
        override_text: Option<String>,
        firewall_confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(svc) = app::services(cx) else {
            return;
        };
        let want = id.clone();
        let shown_for_job = shown.clone();
        app::bg_in(
            window,
            cx,
            move || lookup(&svc, &want, Some(&shown_for_job)),
            move |root: &mut Root, r, window, cx| {
                let q = match r {
                    Ok((q, _)) => Some(q),
                    Err(Lookup::Gone) => None,
                    Err(Lookup::Failed(e)) => {
                        root.toast(
                            ToastLevel::Error,
                            format!("Could not read the quick command: {e}"),
                            cx,
                        );
                        return;
                    }
                };
                let now_fp = q.as_ref().map(QuickCommand::fingerprint);
                if planned.len() > 1 {
                    // Broadcast may have changed while the question was open.
                    root.broadcast_reconcile(true, cx);
                }
                let broadcast_now = if planned.len() > 1 {
                    root.broadcast_targets(cx)
                } else {
                    Vec::new()
                };
                let gates: std::collections::HashMap<PaneId, Gate> = planned
                    .iter()
                    .map(|p| (*p, root.quick_gate_across_windows(*p, cx)))
                    .collect();
                let session_now = root
                    .ws
                    .pane(src)
                    .and_then(|p| p.view.terminal(cx))
                    .map(|t| t.read(cx).session_token());
                let gate_of = |p: PaneId| gates.get(&p).copied().unwrap_or(Gate::NotAtTerminal);
                let damaged = q.as_ref().is_some_and(|q| q.check().is_err())
                    || override_text
                        .as_deref()
                        .is_some_and(|t| check_resolved_text(t).is_err());
                let outcome = quick_run::finish(&FinishFacts {
                    shown: &shown,
                    now: now_fp.as_deref(),
                    damaged,
                    src,
                    active: root.ws.active_pane_id(),
                    session_then: session,
                    session_now,
                    src_gate: gate_of(src),
                    planned: &planned,
                    skipped,
                    broadcast_now: &broadcast_now,
                    gate_of: &gate_of,
                });
                match outcome {
                    Outcome::Stop(a) => {
                        if let Some(m) = quick_run::answer_message(&name, a) {
                            root.toast(ToastLevel::Info, m, cx);
                        }
                    }
                    Outcome::Refuse(why) => {
                        root.toast(ToastLevel::Info, quick_run::refusal_message(&name, why), cx)
                    }
                    Outcome::Send { panes, skipped } => {
                        if let Some(q) = q {
                            let resolved = match override_text {
                                Some(t) => t,
                                None => {
                                    match substitute_placeholders_bounded(&q.text, &HashMap::new())
                                    {
                                        Ok(r) => r,
                                        Err(_) => {
                                            root.toast(
                                                ToastLevel::Info,
                                                quick_run::refusal_message(
                                                    &name,
                                                    quick_run::Refusal::Damaged,
                                                ),
                                                cx,
                                            );
                                            return;
                                        }
                                    }
                                }
                            };
                            if check_resolved_text(&resolved).is_err() {
                                root.toast(
                                    ToastLevel::Info,
                                    quick_run::refusal_message(&name, quick_run::Refusal::Damaged),
                                    cx,
                                );
                                return;
                            }
                            if !firewall_confirmed
                                && (q.enter || has_line_break(&resolved))
                                && crate::prod_shield::firewall_enabled(&root.settings)
                                && root.any_pane_is_prod(&panes, cx)
                            {
                                let custom = crate::prod_shield::custom_rules(&root.settings);
                                if let Some(hit) =
                                    crate::prod_shield::inspect_multiline(&resolved, &custom)
                                {
                                    let this = cx.entity();
                                    let mut details = vec![binding_trust::DetailLine {
                                        label: "Prod Shield rule".into(),
                                        text: crate::ui::display::display_text(&hit.detail, 200),
                                        danger: true,
                                    }];
                                    details.extend(quick_run::detail_lines(&resolved, q.enter));
                                    let spec = app::ConfirmSpec {
                                        title: format!(
                                            "PROD SHIELD: Run '{}'?",
                                            crate::ui::display::display_text(&q.name, 60)
                                        ),
                                        message: format!(
                                            "This quick command targets a Production pane and matched a destructive command rule ({}). Review every line before running.",
                                            crate::ui::display::display_text(&hit.detail, 160)
                                        ),
                                        confirm_label: "Run anyway".into(),
                                        cancel_label: None,
                                        danger: true,
                                        starts_on_confirm: false,
                                        unattended: false,
                                        quiet_period: false,
                                        alt: None,
                                        details,
                                        require_phrase: None,
                                        then: std::rc::Rc::new(move |window, cx| {
                                            let (id, shown, name, panes, resolved) = (
                                                id.clone(),
                                                shown.clone(),
                                                name.clone(),
                                                panes.clone(),
                                                resolved.clone(),
                                            );
                                            this.update(cx, |r, cx| {
                                                r.finish_quick_command_inner(
                                                    id,
                                                    shown,
                                                    name,
                                                    src,
                                                    session,
                                                    panes,
                                                    skipped,
                                                    Some(resolved),
                                                    true,
                                                    window,
                                                    cx,
                                                )
                                            })
                                        }),
                                    };
                                    root.open_dialog(DialogKind::Confirm(spec), window, cx);
                                    return;
                                }
                            }
                            root.deliver_quick(
                                &q.name, &resolved, q.enter, &panes, skipped, window, cx,
                            );
                        }
                    }
                }
            },
        );
    }

    /// Send `text` (with optional `enter`) to each pane of `go` and say so when it was more than one.
    #[allow(clippy::too_many_arguments)]
    fn deliver_quick(
        &mut self,
        cmd_name: &str,
        text: &str,
        enter: bool,
        go: &[PaneId],
        skipped: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fleet_submit = if go.len() >= 2
            && (enter || text.contains(['\r', '\n']))
            && let Some(scope) = self.effective_broadcast(cx).scope()
        {
            let multiline = text.contains(['\r', '\n']);
            let src = self
                .ws
                .active_pane_id()
                .filter(|id| go.contains(id))
                .unwrap_or(go[0]);
            let snap = self.snapshot_fleet_panes(None, go, multiline, false, cx);
            Some((src, scope, snap))
        } else {
            None
        };
        let mut remote = Vec::new();
        for id in go {
            if let Some(t) = self.ws.pane(*id).and_then(|p| p.view.terminal(cx)) {
                t.update(cx, |v, cx| v.run_text(text, enter, cx));
            } else {
                remote.push(*id);
            }
        }
        if !remote.is_empty() {
            crate::window_hub::run_quick_in_panes(Some(self.window_id), &remote, text, enter, cx);
        }
        if let Some((src, scope, snap)) = fleet_submit {
            let hint = if self.ws.pane(src).is_some_and(|p| p.private) {
                ""
            } else if !cmd_name.trim().is_empty() {
                cmd_name
            } else {
                text
            };
            self.commit_fleet_round(src, scope, hint, snap, window, cx);
        }
        let name = crate::ui::display::display_text(cmd_name, 60);
        if go.len() > 1 || skipped > 0 {
            let mut m = format!(
                "Quick command \"{name}\" sent to {} pane{}.",
                go.len(),
                if go.len() == 1 { "" } else { "s" }
            );
            if skipped > 0 {
                m.push_str(&format!(
                    " {skipped} other pane(s) were skipped: not ready for text."
                ));
            }
            self.toast(ToastLevel::Info, m, cx);
        }
        cx.notify();
    }

    /// A shortcut or palette entry names a quick command that was deleted: say so and, when a key
    /// is bound to it, offer to remove the binding.
    pub(super) fn quick_command_gone(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toast(ToastLevel::Info, quick_run::GONE_MESSAGE.into(), cx);
        let action = Action::RunQuickCommand { id };
        let chords: Vec<String> = self
            .keymap
            .chords(&action)
            .iter()
            .map(Chord::pretty)
            .collect();
        if chords.is_empty() {
            return;
        }
        let this = cx.entity();
        let spec = app::ConfirmSpec {
            title: "Quick command not found".into(),
            message: format!(
                "That quick command no longer exists, so {} does nothing. Remove the shortcut?",
                chords.join(", ")
            ),
            confirm_label: "Remove shortcut".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: false,
            // Started by a key: Tab does not move focus for a moment.
            unattended: true,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_window, cx| {
                let action = action.clone();
                this.update(cx, |_r, cx| {
                    app::with_store(
                        cx,
                        move |s| {
                            s.store()
                                .update_settings(|st| {
                                    st.keybindings.retain(|k, _| {
                                        crate::actions::parse(k).ok().as_ref() != Some(&action)
                                    });
                                    binding_trust::apply(st, &[]);
                                })
                                .ok()
                        },
                        |_, _, _| {},
                    );
                })
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// A key bound to a quick command. A binding the user did not make in Settings (an imported
    /// file) asks before its first run, showing the whole text; the confirmation is bound to the
    /// command's id and content, so an edit asks again. Fails closed: with no storage nothing
    /// runs, and a command that does not exist offers to remove the binding.
    pub(super) fn run_bound_quick_command(
        &mut self,
        chord: Chord,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = action.quick_command_id().map(str::to_string) else {
            return;
        };
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so this shortcut was not run.".into(),
                cx,
            );
            return;
        };
        let pending_key = format!("{} {}", chord.to_string_canonical(), action.text());
        if self.shortcut_is_pending(&pending_key) {
            return;
        }
        self.shortcut_lookups.insert(pending_key.clone());
        let records = binding_trust::records(&self.settings);
        let want = id.clone();
        app::bg_in(
            window,
            cx,
            move || lookup(&svc, &want, None),
            move |root: &mut Root, r, window, cx| {
                root.shortcut_lookups.remove(&pending_key);
                let (q, bound) = match r {
                    Ok(v) => v,
                    Err(Lookup::Gone) => return root.quick_command_gone(id, window, cx),
                    Err(Lookup::Failed(e)) => {
                        return root.toast(
                            ToastLevel::Error,
                            format!("Could not read the quick command: {e}"),
                            cx,
                        );
                    }
                };
                let rec = binding_trust::record(&chord, &action, &bound);
                if records.contains(&rec) {
                    return root.run_quick_command(id, None, true, window, cx);
                }
                let content = q.fingerprint();
                let preview_text = if has_placeholders(&q.text) {
                    q.text.clone()
                } else {
                    substitute_placeholders_bounded(&q.text, &HashMap::new())
                        .unwrap_or_else(|_| q.text.clone())
                };
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Run this keyboard shortcut?".into(),
                    message: format!(
                        "{} is bound to run the quick command \"{}\". The binding came from imported or edited settings, not from the Settings dialog. It sends the text below{}. The whole text is listed ({}); scroll to read all of it. Run it now and allow this shortcut?",
                        chord.pretty(),
                        crate::ui::display::display_text(&q.name, 60),
                        if q.enter { " and presses Enter" } else { "" },
                        quick_review::summary(&preview_text),
                    ),
                    confirm_label: "Run and allow".into(),
                    cancel_label: None,
                    danger: true,
                    starts_on_confirm: false,
                    unattended: true,
                    quiet_period: false,
                    alt: None,
                    details: quick_run::detail_lines(&preview_text, q.enter),
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        let (rec, id, content) = (rec.clone(), id.clone(), content.clone());
                        this.update(cx, |r, cx| {
                            r.remember_binding(rec, cx);
                            // The run marks the shown content reviewed (compare and set) and
                            // does not ask a second time about the same text.
                            r.run_quick_command(id, Some(content), true, window, cx);
                        })
                    }),
                };
                root.open_dialog_with_role(
                    DialogKind::Confirm(spec),
                    ModalRole::ShortcutTrust(pending_key),
                    window,
                    cx,
                );
            },
        );
    }
}
