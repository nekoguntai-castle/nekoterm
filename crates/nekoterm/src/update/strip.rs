//! The notice: a slim strip under the tab bar (like the temporary-profile banner), not a modal.
//! "NekoTerm X.Y.Z is available" (or "... is downloaded and ready to install"), Details, and a close button that means Later.

use super::{UpdateController, UpdateEvent};
use crate::ui::palette::{Palette, hsla};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{Context, InteractiveElement, ParentElement, Stateful, Styled, div, px};
use nekoterm_core::update::Version;

pub fn strip(
    p: &Palette,
    version: Version,
    ready: bool,
    cx: &mut Context<UpdateController>,
) -> Stateful<gpui::Div> {
    div()
        .id("update-notice")
        .w_full()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .bg(hsla(p.raised))
        .border_b_1()
        .border_color(hsla(p.border))
        .text_size(px(12.0))
        .text_color(hsla(p.text))
        // The version is digits and dots (parsed strictly); nothing from the server is in this line.
        .child(div().child(if ready {
            format!("NekoTerm {version} is downloaded and ready to install.")
        } else {
            format!("NekoTerm {version} is available.")
        }))
        .child(button(
            "update-details",
            "Details",
            ButtonKind::Ghost,
            true,
            p,
            cx.listener(|_this, _e, _w, cx| cx.emit(UpdateEvent::OpenDetails)),
        ))
        .child(div().flex_1())
        .child(button(
            "update-later",
            "\u{00d7}",
            ButtonKind::Ghost,
            true,
            p,
            cx.listener(|this, _e, _w, cx| this.later(cx)),
        ))
}
