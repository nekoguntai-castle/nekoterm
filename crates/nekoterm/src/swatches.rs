//! Colours chosen from a row of squares instead of typed as `#rrggbb`: the label colours of
//! Settings and the highlight colours of keyword rules. The stored text is the same hex text as
//! before; a colour made earlier that is not one of the squares shows as one more square.

use crate::ui::palette::{Palette, hsla};
use crate::ui::text_field::TextField;
use gpui::{
    Context, Div, ElementId, Entity, InteractiveElement, ParentElement, StatefulInteractiveElement,
    Styled, div, px,
};
use nekoterm_store::Color;
use nekoterm_store::env_label;

/// The colours offered: name and `#rrggbb`. Chosen to read on light and dark themes.
/// A strip wide enough for every square on one line (9 squares of 18 px and 8 gaps of 4 px make
/// 194 px), with some room over.
pub const STRIP_WIDTH: f32 = 204.0;

pub const SWATCHES: [(&str, &str); 9] = [
    ("Red", "#e5484d"),
    ("Orange", "#f76b15"),
    ("Yellow", "#f5d90a"),
    ("Green", "#30a46c"),
    ("Teal", "#12a594"),
    ("Blue", "#0091ff"),
    ("Violet", "#8b5cf6"),
    ("Pink", "#e93d82"),
    ("Grey", "#889096"),
];

/// One square: its name, its hex text, and whether it is the chosen colour.
pub type Choice = (String, String, bool);

/// The squares to draw for the stored colour text `current`: every offered colour with whether it
/// is the one chosen, plus the stored colour at the end when it is none of them.
pub fn swatch_choices(current: &str) -> Vec<Choice> {
    let cur = env_label::parse_color(current.trim());
    let mut out: Vec<Choice> = SWATCHES
        .iter()
        .map(|(name, hex)| {
            let on = cur.is_some() && env_label::parse_color(hex) == cur;
            ((*name).to_string(), (*hex).to_string(), on)
        })
        .collect();
    if let Some(c) = cur
        && !out.iter().any(|(_, _, on)| *on)
    {
        out.push(("Current colour".to_string(), c.to_hex(), true));
    }
    out
}

/// A row of colour squares. A click writes that colour into `field` (which then saves as any
/// change to it does). With `allow_none` a first square clears the field.
pub fn swatch_strip<V: 'static>(
    id: &str,
    field: &Entity<TextField>,
    allow_none: bool,
    width: f32,
    p: &Palette,
    cx: &mut Context<V>,
) -> Div {
    let current = field.read(cx).text().to_string();
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .flex_wrap()
        .w(px(width));
    let any = env_label::parse_color(current.trim()).is_some();
    if allow_none {
        let f = field.clone();
        row = row.child(crate::ui::tooltip::with_tooltip(
            div()
                .id(ElementId::Name(format!("{id}-none").into()))
                .h(px(18.0))
                .px(px(6.0))
                .rounded(px(3.0))
                .border_2()
                .border_color(hsla(if any { p.border } else { p.text }))
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .cursor_pointer()
                .on_click(cx.listener(move |_this, _e, _w, cx| {
                    f.update(cx, |f, cx| f.set_text("", cx));
                }))
                .child("None"),
            "No colour",
            *p,
        ));
    }
    for (i, (name, hex, on)) in swatch_choices(&current).into_iter().enumerate() {
        let c = env_label::parse_color(&hex).unwrap_or(Color::new(0x80, 0x80, 0x80));
        let f = field.clone();
        let text = hex.clone();
        row = row.child(crate::ui::tooltip::with_tooltip(
            div()
                .id(ElementId::Name(format!("{id}-{i}").into()))
                .size(px(18.0))
                .rounded(px(3.0))
                .border_2()
                .border_color(hsla(if on { p.text } else { p.border }))
                .bg(hsla(c))
                .cursor_pointer()
                .on_click(cx.listener(move |_this, _e, _w, cx| {
                    f.update(cx, |f, cx| f.set_text(&text, cx));
                })),
            name,
            *p,
        ));
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_colour_is_one_the_label_store_accepts() {
        for (name, hex) in SWATCHES {
            assert!(env_label::parse_color(hex).is_some(), "{name} {hex}");
        }
    }

    #[test]
    fn the_stored_colour_is_the_chosen_swatch() {
        let c = swatch_choices("#8B5CF6");
        assert_eq!(c.len(), SWATCHES.len());
        let chosen: Vec<&str> = c
            .iter()
            .filter(|(_, _, on)| *on)
            .map(|(n, _, _)| n.as_str())
            .collect();
        assert_eq!(chosen, ["Violet"]);
    }

    #[test]
    fn a_colour_made_earlier_keeps_showing_as_chosen() {
        let c = swatch_choices("#123456");
        assert_eq!(c.len(), SWATCHES.len() + 1);
        let last = c.last().unwrap();
        assert!(last.2 && last.1 == "#123456", "{last:?}");
        assert_eq!(c.iter().filter(|(_, _, on)| *on).count(), 1);
    }

    #[test]
    fn no_colour_is_chosen_when_the_text_is_not_a_colour() {
        assert!(swatch_choices("").iter().all(|(_, _, on)| !on));
        assert_eq!(swatch_choices("nonsense").len(), SWATCHES.len());
    }
}
