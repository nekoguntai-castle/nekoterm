//! The status strip at the bottom of a tab whose session ended but stays open.
//! Local and SSH tabs draw it with this one function.

use crate::theme::{Theme, hsla};
use alacritty_terminal::vte::ansi::Rgb;
use gpui::{AnyElement, IntoElement, ParentElement, SharedString, Styled, div, px};

pub fn end_banner_sized(
    theme: &Theme,
    font_family: SharedString,
    font_size: f32,
    msg: String,
    color: Rgb,
) -> AnyElement {
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .px_3()
        .py_1()
        .bg(hsla(theme.tab_bar_bg))
        .border_t_1()
        .border_color(hsla(color))
        .child(
            div()
                .font_family(font_family)
                .text_size(px(font_size))
                .text_color(hsla(color))
                .child(msg),
        )
        .into_any_element()
}
