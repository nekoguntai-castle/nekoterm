//! Freeform text edited in its own small window: a field, a message that says at once when the text
//! cannot be used, optional buttons that insert a part (a file name part, a variable), an optional
//! preview line, and Save / Cancel. Settings rows that hold such text (a log file name pattern, the
//! text of a quick command) show a one-line summary and an Edit button that opens this.

use crate::app::AppRequest;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{T_BODY, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, message_slot};
use gpui::{
    App, AppContext, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, Render, Styled, Subscription, WeakEntity, Window, div, px,
};
use std::rc::Rc;

/// A button that puts `insert` into the text at the cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub label: String,
    pub insert: String,
}

pub struct TextEditSpec {
    pub title: String,
    pub hint: String,
    pub placeholder: String,
    pub initial: String,
    /// 1 for a single line; more for a taller field that takes line breaks.
    pub rows: usize,
    pub max_chars: usize,
    pub parts: Vec<Part>,
    /// `Err(why)` when the text cannot be saved; shown at once and disables Save.
    pub validate: fn(&str) -> Result<(), String>,
    /// A line shown under the field made from the text as it is now, if any.
    pub preview: Option<fn(&str) -> String>,
}

type Save = Rc<dyn Fn(String, &mut App)>;
/// Ask the owner to close the window `id`; false when the owner is gone and could not.
type Close = Rc<dyn Fn(EntityId, &mut App) -> bool>;

pub struct TextEditDialog {
    spec: TextEditSpec,
    field: Entity<TextField>,
    focus: FocusHandle,
    /// What had the keyboard when the window opened (the button that opened it): the keyboard
    /// goes back there when the window closes.
    back: Option<FocusHandle>,
    window: gpui::AnyWindowHandle,
    done: bool,
    save: Save,
    close: Close,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for TextEditDialog {}

impl Focusable for TextEditDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Open the text window for the view the context belongs to. `on_save` runs on that view with the
/// text when Save is pressed; Cancel and Esc change nothing.
pub fn open_text_editor<V: EventEmitter<AppRequest> + 'static>(
    spec: TextEditSpec,
    on_save: impl Fn(&mut V, String, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let me: WeakEntity<V> = cx.entity().downgrade();
    let save: Save = {
        let me = me.clone();
        let on_save = Rc::new(on_save);
        Rc::new(move |text, app| {
            let on_save = on_save.clone();
            let _ = me.update(app, |v, cx| on_save(v, text, cx));
        })
    };
    let close: Close = Rc::new(move |id, app| {
        me.update(app, |_, cx| cx.emit(AppRequest::CloseDialogOf(id)))
            .is_ok()
    });
    let dlg = cx.new(|cx| TextEditDialog::new(spec, save, close, window, cx));
    let focus = dlg.read(cx).focus.clone();
    cx.emit(AppRequest::Open(crate::app::DialogKind::Custom {
        view: dlg.into(),
        focus,
    }));
}

/// Build a [`DialogKind::Custom`] text editor for a caller that emits its own dialog-open event
/// (such as [`crate::ai_panel::AiPanel`]). When closed, the dialog emits `AppRequest::CloseDialog`.
pub fn build_text_editor_dialog<V: 'static>(
    spec: TextEditSpec,
    on_save: impl Fn(&mut V, String, &mut Context<V>) + 'static,
    window: &mut Window,
    cx: &mut Context<V>,
) -> crate::app::DialogKind {
    let me: WeakEntity<V> = cx.entity().downgrade();
    let save: Save = {
        let on_save = Rc::new(on_save);
        Rc::new(move |text, app| {
            let on_save = on_save.clone();
            let _ = me.update(app, |v, cx| on_save(v, text, cx));
        })
    };
    let close: Close = Rc::new(|_id, _app| false);
    let dlg = cx.new(|cx| TextEditDialog::new(spec, save, close, window, cx));
    let focus = dlg.read(cx).focus.clone();
    crate::app::DialogKind::Custom {
        view: dlg.into(),
        focus,
    }
}

impl TextEditDialog {
    fn new(
        spec: TextEditSpec,
        save: Save,
        close: Close,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let back = window.focused(cx);
        let field = cx.new(|cx| {
            let f = TextField::new("text-edit-field", cx);
            // `multiline` makes a new buffer, so it comes before the text is set.
            let f = if spec.rows > 1 {
                f.multiline(spec.rows)
            } else {
                f
            };
            f.placeholder(spec.placeholder.clone())
                .with_max_chars(spec.max_chars)
                .with_text(&spec.initial)
        });
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => cx.notify(),
                FieldEvent::Submit => this.submit(cx),
                FieldEvent::Cancel => this.cancel(cx),
            },
        );
        field.update(cx, |f, cx| {
            f.select_all(cx);
            f.focus(window);
        });
        TextEditDialog {
            spec,
            field,
            focus: cx.focus_handle(),
            back,
            window: window.window_handle(),
            done: false,
            save,
            close,
            _sub: sub,
        }
    }

    /// Put the keyboard back where it was, once the close has been handled.
    fn give_back(&self, cx: &mut Context<Self>) {
        if let Some(h) = self.back.clone() {
            let win = self.window;
            // A little later, so the key-up of an Enter that saved the window does not click the
            // button it comes back to (a key-up on a focused button is a click).
            cx.defer(move |cx| {
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let _ = cx.update(|cx| win.update(cx, |_, window, _| window.focus(&h)));
                })
                .detach();
            });
        }
    }

    /// Close the window. When the owner cannot (it is gone), ask for the top window to close, so
    /// this one can always be dismissed. Done is set once a close was asked for.
    fn close_now(&mut self, cx: &mut Context<Self>) {
        if !(self.close)(cx.entity_id(), cx) {
            cx.emit(AppRequest::CloseDialog);
        }
        self.done = true;
        self.give_back(cx);
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.done {
            return;
        }
        self.close_now(cx);
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.done {
            return;
        }
        let text = self.field.read(cx).text().to_string();
        if (self.spec.validate)(&text).is_err() {
            cx.notify();
            return;
        }
        self.close_now(cx);
        (self.save)(text, cx);
    }
}

impl Render for TextEditDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let text = self.field.read(cx).text().to_string();
        let problem = (self.spec.validate)(&text).err();
        let mut body = div()
            .vbox()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text_dim))
                    .child(self.spec.hint.clone()),
            )
            .child(self.field.clone());
        if !self.spec.parts.is_empty() {
            let mut row = div().hbox().flex_wrap().gap(px(6.0));
            for (i, part) in self.spec.parts.iter().enumerate() {
                let insert = part.insert.clone();
                row = row.child(
                    Btn::secondary(("text-edit-part", i), part.label.clone(), &p).on(cx.listener(
                        move |this, _e, w, cx| {
                            let insert = insert.clone();
                            this.field.update(cx, |f, cx| {
                                f.insert_text(&insert, cx);
                                f.focus(w);
                            });
                        },
                    )),
                );
            }
            body = body.child(row);
        }
        if let Some(make) = self.spec.preview
            && problem.is_none()
        {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(display_text(&make(&text), 200)),
            );
        }
        body = body.child(message_slot(
            problem.clone().map(|e| (e.into(), p.danger)),
            1,
        ));
        let footer = dialog_footer()
            .child(
                Btn::secondary("text-edit-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel(cx))),
            )
            .child(
                Btn::primary("text-edit-save", "Save", &p)
                    .enabled(problem.is_none())
                    .on(cx.listener(|this, _e, _w, cx| this.submit(cx))),
            )
            .into_any_element();
        dialog_root(
            "text-edit-dialog",
            &self.focus,
            cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    this.cancel(cx);
                    cx.stop_propagation();
                }
            }),
        )
        .child(modal_frame(
            &p,
            window,
            self.spec.title.clone(),
            520.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}
