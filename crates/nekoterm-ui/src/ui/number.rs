//! Number field: a text field restricted to digits (and `.` / `-` when allowed) with a
//! range, step buttons and Up/Down keys. Out-of-range or empty input is reported as
//! invalid (red border) and `value()` is `None` until it is fixed.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{T_SMALL, srem};
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, div, px,
};

pub enum NumberEvent {
    Changed,
    Submit,
    Cancel,
}

/// Parse and range-check text. Pure.
pub fn parse_in_range(text: &str, min: f64, max: f64, integer: bool) -> Result<f64, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("enter a number".into());
    }
    let v: f64 = t.parse().map_err(|_| "not a number".to_string())?;
    if integer && v.fract() != 0.0 {
        return Err("whole numbers only".into());
    }
    if !(min..=max).contains(&v) {
        return Err(format!("must be between {min} and {max}"));
    }
    Ok(v)
}

/// Step a value, clamped to the range.
pub fn stepped(v: f64, step: f64, dir: i32, min: f64, max: f64) -> f64 {
    (v + step * f64::from(dir)).clamp(min, max)
}

pub struct NumberField {
    field: Entity<TextField>,
    min: f64,
    max: f64,
    step: f64,
    integer: bool,
    error: Option<String>,
    palette: Palette,
    _sub: Subscription,
}

impl EventEmitter<NumberEvent> for NumberField {}

impl Focusable for NumberField {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.field.read(cx).focus_handle(cx)
    }
}

impl NumberField {
    pub fn new(
        id: &'static str,
        value: f64,
        min: f64,
        max: f64,
        step: f64,
        integer: bool,
        cx: &mut Context<Self>,
    ) -> NumberField {
        let charset = if integer && min >= 0.0 {
            Charset::Digits
        } else {
            Charset::Number
        };
        let text = if integer {
            format!("{}", value as i64)
        } else {
            format!("{value}")
        };
        let field = cx.new(|cx| {
            TextField::new(id, cx)
                .with_charset(charset)
                .with_max_chars(12)
                .with_text(&text)
        });
        let sub = cx.subscribe(&field, |this, _f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                this.revalidate(cx);
                cx.emit(NumberEvent::Changed);
            }
            FieldEvent::Submit => cx.emit(NumberEvent::Submit),
            FieldEvent::Cancel => cx.emit(NumberEvent::Cancel),
        });
        let mut n = NumberField {
            field,
            min,
            max,
            step,
            integer,
            error: None,
            palette: crate::ui::palette::current(cx),
            _sub: sub,
        };
        n.revalidate(cx);
        n
    }

    fn revalidate(&mut self, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text().to_string();
        self.error = parse_in_range(&text, self.min, self.max, self.integer).err();
        let bad = self.error.is_some();
        self.field.update(cx, |f, cx| f.set_invalid(bad, cx));
        cx.notify();
    }

    pub fn value(&self, cx: &gpui::App) -> Option<f64> {
        parse_in_range(self.field.read(cx).text(), self.min, self.max, self.integer).ok()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn set_value(&mut self, v: f64, cx: &mut Context<Self>) {
        let text = if self.integer {
            format!("{}", v as i64)
        } else {
            format!("{v}")
        };
        self.field.update(cx, |f, cx| f.set_text(&text, cx));
        self.revalidate(cx);
    }

    pub fn set_palette(&mut self, p: Palette, cx: &mut Context<Self>) {
        self.palette = p;
        self.field.update(cx, |f, _| f.set_palette(p));
    }

    fn step_by(&mut self, dir: i32, cx: &mut Context<Self>) {
        let cur = self.value(cx).unwrap_or(self.min);
        self.set_value(stepped(cur, self.step, dir, self.min, self.max), cx);
        cx.emit(NumberEvent::Changed);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "up" => {
                self.step_by(1, cx);
                cx.stop_propagation();
            }
            "down" => {
                self.step_by(-1, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for NumberField {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_key_down(cx.listener(Self::on_key))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(4.0))
                    .items_center()
                    .child(div().w(px(110.0)).child(self.field.clone()))
                    .child(button(
                        "num-dec",
                        "\u{2212}",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.step_by(-1, cx)),
                    ))
                    .child(button(
                        "num-inc",
                        "+",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.step_by(1, cx)),
                    )),
            );
        if let Some(e) = &self.error {
            col = col.child(
                div()
                    .text_size(srem(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child(e.clone()),
            );
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_and_format_checks() {
        assert_eq!(parse_in_range("14", 6.0, 72.0, true), Ok(14.0));
        assert_eq!(parse_in_range(" 14 ", 6.0, 72.0, true), Ok(14.0));
        assert!(parse_in_range("", 6.0, 72.0, true).is_err());
        assert!(parse_in_range("abc", 6.0, 72.0, true).is_err());
        assert!(
            parse_in_range("5", 6.0, 72.0, true)
                .unwrap_err()
                .contains("between")
        );
        assert!(parse_in_range("73", 6.0, 72.0, true).is_err());
        assert!(
            parse_in_range("14.5", 6.0, 72.0, true)
                .unwrap_err()
                .contains("whole")
        );
        assert_eq!(parse_in_range("14.5", 6.0, 72.0, false), Ok(14.5));
        assert!(parse_in_range("--3", -10.0, 10.0, true).is_err());
        assert_eq!(parse_in_range("-3", -10.0, 10.0, true), Ok(-3.0));
    }

    #[test]
    fn stepping_clamps() {
        assert_eq!(stepped(14.0, 1.0, 1, 6.0, 72.0), 15.0);
        assert_eq!(stepped(6.0, 1.0, -1, 6.0, 72.0), 6.0);
        assert_eq!(stepped(72.0, 1.0, 1, 6.0, 72.0), 72.0);
    }
}
