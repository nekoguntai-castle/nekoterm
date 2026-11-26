//! Hover tooltip for stateful divs.

use crate::ui::palette::{Palette, hsla};
use gpui::AppContext as _;
use gpui::{
    AnyView, App, Context, Div, IntoElement, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, px,
};

pub struct TooltipView {
    text: SharedString,
    palette: Palette,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        // Offset so the box does not sit under the pointer.
        div().pl(px(10.0)).pt(px(14.0)).child(
            div()
                .max_w(px(320.0))
                .px_2()
                .py_1()
                .bg(hsla(p.raised))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(4.0))
                .shadow_md()
                .text_size(px(12.0))
                .text_color(hsla(p.text))
                .child(self.text.clone()),
        )
    }
}

/// Builder for `.tooltip(...)`.
pub fn tooltip(
    text: impl Into<SharedString>,
    palette: Palette,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |_window, cx| {
        let text = text.clone();
        cx.new(|_| TooltipView { text, palette }).into()
    }
}

pub fn with_tooltip(
    el: Stateful<Div>,
    text: impl Into<SharedString>,
    palette: Palette,
) -> Stateful<Div> {
    el.tooltip(tooltip(text, palette))
}
