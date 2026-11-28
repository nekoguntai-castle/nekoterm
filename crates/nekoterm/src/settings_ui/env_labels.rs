//! "Environment labels" on the General page: the three built-in labels (only whether each shows
//! its badge) and the user's own (name, badge text, colour, badge), added and removed here. The
//! rows are written to `ui.env_labels` as they are typed; a row with a problem is marked and not
//! saved until it is fixed. What a label looks like on a tab is `tab_mark`; what the setting holds
//! and what makes an entry usable is `nekoterm_store::env_label`, the one place that decides.

use super::SettingsDialog;
use crate::tab_mark;
use crate::ui::palette::{Palette, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, checkbox, section_title};
use gpui::{AppContext, Context, Div, Entity, ParentElement, Styled, Subscription, div, px};
use nekoterm_store::Color;
use nekoterm_store::env_label::{self, EnvLabel, MAX_CUSTOM, MAX_NAME, MAX_SHORT, SETTING_KEY};
use serde_json::{Value, json};

pub struct EnvRow {
    pub id: String,
    pub name: Entity<TextField>,
    pub short: Entity<TextField>,
    pub color: Entity<TextField>,
    pub badge: bool,
    pub _subs: Vec<Subscription>,
}

#[derive(Default)]
pub struct EnvUi {
    /// Whether the rows were read from the settings yet (done when the page is first drawn).
    pub opened: bool,
    pub rows: Vec<EnvRow>,
}

/// The stored entry for a row's texts, and whether it is usable (the store's own check).
fn entry(id: &str, name: &str, short: &str, color: &str, badge: bool) -> (Value, bool) {
    let v = json!({
        "id": id,
        "name": name.trim(),
        "short": short.trim(),
        "color": color.trim(),
        "badge": badge,
    });
    let ok = env_label::labels(Some(&json!([v]))).len() == 4;
    (v, ok)
}

impl SettingsDialog {
    fn env_labels_now(&self) -> Vec<EnvLabel> {
        env_label::labels(self.s.extra.get(SETTING_KEY))
    }

    fn env_open(&mut self, cx: &mut Context<Self>) {
        self.env.opened = true;
        let customs: Vec<EnvLabel> = self
            .env_labels_now()
            .into_iter()
            .filter(|l| !l.builtin)
            .collect();
        for l in customs {
            let row = self.env_row(
                l.id.clone(),
                &l.name,
                &l.short,
                &l.color.to_hex(),
                l.badge,
                cx,
            );
            self.env.rows.push(row);
        }
    }

    fn env_row(
        &mut self,
        id: String,
        name: &str,
        short: &str,
        color: &str,
        badge: bool,
        cx: &mut Context<Self>,
    ) -> EnvRow {
        let p = crate::ui::palette::current(cx);
        let mut subs = Vec::new();
        let mut make = |tag: &str, text: &str, max: usize, cx: &mut Context<Self>| {
            let f = cx.new(|cx| {
                TextField::new(format!("env-{tag}-{id}"), cx)
                    .with_text(text)
                    .with_max_chars(max)
            });
            f.update(cx, |f, _| f.set_palette(p));
            subs.push(cx.subscribe(&f, |this, _f, ev: &FieldEvent, cx| {
                if matches!(ev, FieldEvent::Changed) {
                    this.env_save(cx);
                }
            }));
            f
        };
        let name = make("name", name, MAX_NAME, cx);
        let short = make("short", short, MAX_SHORT, cx);
        let color = make("color", color, 7, cx);
        EnvRow {
            id,
            name,
            short,
            color,
            badge,
            _subs: subs,
        }
    }

    /// Write the rows that are usable (and mark the ones that are not), keeping the built-ins'
    /// badge choices as they are now.
    fn env_save(&mut self, cx: &mut Context<Self>) {
        let mut all: Vec<EnvLabel> = self
            .env_labels_now()
            .into_iter()
            .filter(|l| l.builtin)
            .collect();
        for row in &self.env.rows {
            let (n, s, c) = (
                row.name.read(cx).text().to_string(),
                row.short.read(cx).text().to_string(),
                row.color.read(cx).text().to_string(),
            );
            let (v, ok) = entry(&row.id, &n, &s, &c, row.badge);
            if ok {
                all.extend(
                    env_label::labels(Some(&json!([v])))
                        .into_iter()
                        .filter(|l| !l.builtin),
                );
            }
            let bad_color = env_label::parse_color(c.trim()).is_none();
            let bad_name = !ok && !bad_color;
            row.name.update(cx, |f, cx| f.set_invalid(bad_name, cx));
            row.color.update(cx, |f, cx| f.set_invalid(bad_color, cx));
        }
        let v = env_label::to_setting(&all);
        self.env_queue(v, cx);
    }

    fn env_queue(&mut self, v: Value, cx: &mut Context<Self>) {
        self.queue(
            SETTING_KEY,
            move |s| {
                if v.as_array().is_some_and(Vec::is_empty) {
                    s.extra.remove(SETTING_KEY);
                } else {
                    s.extra.insert(SETTING_KEY.to_string(), v.clone());
                }
            },
            cx,
        );
    }

    fn env_toggle_builtin(&mut self, id: String, badge: bool, cx: &mut Context<Self>) {
        let mut all = self.env_labels_now();
        if let Some(l) = all.iter_mut().find(|l| l.id == id) {
            l.badge = badge;
        }
        self.env_queue(env_label::to_setting(&all), cx);
    }

    fn env_add(&mut self, cx: &mut Context<Self>) {
        if self.env.rows.len() >= MAX_CUSTOM {
            return;
        }
        let row = self.env_row(env_label::new_custom_id(), "", "", "#8b5cf6", true, cx);
        self.env.rows.push(row);
        cx.notify();
    }

    fn env_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        self.env.rows.retain(|r| r.id != id);
        self.env_save(cx);
        cx.notify();
    }

    pub(super) fn render_env_labels(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        if !self.env.opened {
            self.env_open(cx);
        }
        let dim = |t: &str| {
            div()
                .text_size(px(12.0))
                .text_color(hsla(p.text_dim))
                .child(t.to_string())
        };
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(section_title("Environment labels", p))
            .child(dim(
                "A label marks a tab with a bar (and a badge) so a production host is not mistaken for a test one. Set it on a bookmark, a folder or a profile: a bookmark's label beats its folder's, and a folder's beats its profile's. The bar's shape also tells sessions apart without colour.",
            ));
        for l in self.env_labels_now().into_iter().filter(|l| l.builtin) {
            let (id, badge) = (l.id.clone(), l.badge);
            let m = tab_mark::visible(l.color, p);
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(3.0)).h(px(18.0)).bg(hsla(m)))
                    .child(div().w(px(110.0)).child(l.name.clone()))
                    .child(
                        div()
                            .w(px(50.0))
                            .text_color(hsla(p.text_dim))
                            .child(l.short.clone()),
                    )
                    .child(checkbox(
                        gpui::ElementId::Name(format!("env-badge-{}", l.id).into()),
                        "Show the badge",
                        badge,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.env_toggle_builtin(id.clone(), !badge, cx)
                        }),
                    )),
            );
        }
        col = col.child(dim(
            "Your own labels: name, badge text (up to 6 characters) and a colour like #8b5cf6.",
        ));
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            Entity<TextField>,
            Entity<TextField>,
            Entity<TextField>,
            bool,
        )> = self
            .env
            .rows
            .iter()
            .map(|r| {
                (
                    r.id.clone(),
                    r.name.clone(),
                    r.short.clone(),
                    r.color.clone(),
                    r.badge,
                )
            })
            .collect();
        for (id, name, short, color, badge) in rows {
            let swatch = env_label::parse_color(color.read(cx).text().trim())
                .map(|c| tab_mark::visible(c, p))
                .unwrap_or(Color::new(0x80, 0x80, 0x80));
            let (id_b, id_d) = (id.clone(), id.clone());
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(3.0)).h(px(18.0)).bg(hsla(swatch)))
                    .child(div().w(px(150.0)).child(name))
                    .child(div().w(px(70.0)).child(short))
                    .child(div().w(px(90.0)).child(color))
                    .child(checkbox(
                        gpui::ElementId::Name(format!("env-rowbadge-{id}").into()),
                        "Badge",
                        badge,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| {
                            if let Some(r) = this.env.rows.iter_mut().find(|r| r.id == id_b) {
                                r.badge = !r.badge;
                            }
                            this.env_save(cx);
                            cx.notify();
                        }),
                    ))
                    .child(button(
                        gpui::ElementId::Name(format!("env-del-{id}").into()),
                        "Delete",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(move |this, _e, _w, cx| this.env_delete(&id_d, cx)),
                    )),
            );
        }
        col.child(div().flex().child(button(
            "env-add",
            "Add a label",
            ButtonKind::Secondary,
            self.env.rows.len() < MAX_CUSTOM,
            p,
            cx.listener(|this, _e, _w, cx| this.env_add(cx)),
        )))
    }
}
