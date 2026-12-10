//! Short names for the flex-container call sequences that fill the screens. Each method is
//! exactly the calls named in its doc, in that order (style application order matters), so
//! `.vbox()` and `.flex().flex_col()` build the same element.
use gpui::Styled;

pub trait LayoutExt: Styled + Sized {
    /// `.flex().flex_col()`
    fn vbox(self) -> Self {
        self.flex().flex_col()
    }
    /// `.flex().flex_row()`
    fn hbox(self) -> Self {
        self.flex().flex_row()
    }
    /// `.flex().flex_col().items_center()`
    fn vbox_center(self) -> Self {
        self.flex().flex_col().items_center()
    }
    /// `.flex().flex_row().items_center()`
    fn hbox_center(self) -> Self {
        self.flex().flex_row().items_center()
    }
    /// `.flex().items_center()`
    fn flex_items_center(self) -> Self {
        self.flex().items_center()
    }
    /// `.flex().items_center().justify_center()`
    fn flex_center(self) -> Self {
        self.flex().items_center().justify_center()
    }
}

impl<T: Styled + Sized> LayoutExt for T {}
