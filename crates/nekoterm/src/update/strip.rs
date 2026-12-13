//! The notice: a slim strip under the tab bar (like the temporary-profile banner), not a modal.
//! "NekoTerm X.Y.Z is available" (or "... is downloaded and ready to install"), Details, and a close button that means Later.

use super::{UpdateController, UpdateEvent};
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::T_SMALL;
use crate::ui::widgets::Btn;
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
        .hbox_center()
        .gap_2()
        .px_3()
        .py_1()
        .bg(hsla(p.raised))
        .border_b_1()
        .border_color(hsla(p.border))
        .text_size(px(T_SMALL))
        .text_color(hsla(p.text))
        // The version is digits and dots (parsed strictly); nothing from the server is in this line.
        .child(div().child(if ready {
            format!("NekoTerm {version} is downloaded and ready to install.")
        } else {
            format!("NekoTerm {version} is available.")
        }))
        .child(
            Btn::ghost("update-details", "Details", p)
                .on(cx.listener(|_this, _e, _w, cx| cx.emit(UpdateEvent::OpenDetails))),
        )
        .child(div().flex_1())
        .child(
            Btn::ghost("update-later", "\u{00d7}", p)
                .on(cx.listener(|this, _e, _w, cx| this.later(cx))),
        )
}
