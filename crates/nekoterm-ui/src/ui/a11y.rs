//! AccessKit-ready semantic accessibility metadata contract (zero external dependencies).
//!
//! GPUI 0.2.2 does not yet expose an OS accessibility tree (AccessKit) hook on elements. This
//! module establishes a single uniform semantic seam (`A11yRole`, `A11yLive`, `A11yProps`, and
//! `focus_ring_style`) attached to core primitives (`Btn`, `checkbox`, `TextField`, `modal_frame`,
//! `ToastHost`) so future GPUI AccessKit support plugs into one place without rewriting views.

use crate::ui::palette::Palette;
use crate::ui::widgets::{RING_GAP, RING_WIDTH};
use gpui::SharedString;

/// Semantic role aligned with WAI-ARIA / AccessKit `Role`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum A11yRole {
    Button,
    Checkbox,
    TextInput,
    Dialog,
    Alert,
    Status,
    Menu,
    MenuItem,
    List,
    ListItem,
    Tab,
    TabList,
    Toolbar,
    Region,
}

impl A11yRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            A11yRole::Button => "button",
            A11yRole::Checkbox => "checkbox",
            A11yRole::TextInput => "textbox",
            A11yRole::Dialog => "dialog",
            A11yRole::Alert => "alert",
            A11yRole::Status => "status",
            A11yRole::Menu => "menu",
            A11yRole::MenuItem => "menuitem",
            A11yRole::List => "list",
            A11yRole::ListItem => "listitem",
            A11yRole::Tab => "tab",
            A11yRole::TabList => "tablist",
            A11yRole::Toolbar => "toolbar",
            A11yRole::Region => "region",
        }
    }
}

/// Live-region politeness aligned with WAI-ARIA `aria-live` / AccessKit `Live`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum A11yLive {
    #[default]
    Off,
    Polite,
    Assertive,
}

/// Semantic properties attached to an interactive or structural UI primitive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct A11yProps {
    pub role: A11yRole,
    pub label: Option<SharedString>,
    pub description: Option<SharedString>,
    pub checked: Option<bool>,
    pub disabled: bool,
    pub expanded: Option<bool>,
    pub live: A11yLive,
    pub invalid: bool,
    pub password: bool,
}

impl A11yProps {
    pub fn new(role: A11yRole) -> Self {
        Self {
            role,
            label: None,
            description: None,
            checked: None,
            disabled: false,
            expanded: None,
            live: A11yLive::Off,
            invalid: false,
            password: false,
        }
    }

    pub fn button(label: impl Into<SharedString>) -> Self {
        Self::new(A11yRole::Button).label(label)
    }

    pub fn checkbox(label: impl Into<SharedString>, checked: bool) -> Self {
        Self::new(A11yRole::Checkbox).label(label).checked(checked)
    }

    pub fn text_input(label: impl Into<SharedString>) -> Self {
        Self::new(A11yRole::TextInput).label(label)
    }

    pub fn dialog(title: impl Into<SharedString>) -> Self {
        Self::new(A11yRole::Dialog).label(title)
    }

    pub fn alert(text: impl Into<SharedString>) -> Self {
        Self::new(A11yRole::Alert)
            .label(text)
            .live(A11yLive::Assertive)
    }

    pub fn status(text: impl Into<SharedString>) -> Self {
        Self::new(A11yRole::Status)
            .label(text)
            .live(A11yLive::Polite)
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        let s: SharedString = label.into();
        if !s.is_empty() {
            self.label = Some(s);
        }
        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        let s: SharedString = description.into();
        if !s.is_empty() {
            self.description = Some(s);
        }
        self
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = Some(expanded);
        self
    }

    pub fn live(mut self, live: A11yLive) -> Self {
        self.live = live;
        self
    }

    pub fn invalid(mut self, invalid: bool) -> Self {
        self.invalid = invalid;
        self
    }

    pub fn password(mut self, password: bool) -> Self {
        self.password = password;
        self
    }
}

/// Focus ring thickness and gap in logical pixels for the active palette and contrast mode.
/// High-contrast mode increases ring width slightly so keyboard focus stands out unambiguously.
pub fn focus_ring_style(p: &Palette, high_contrast: bool) -> (f32, f32, gpui::Hsla) {
    let width = if high_contrast {
        RING_WIDTH + 1.0
    } else {
        RING_WIDTH
    };
    let gap = RING_GAP;
    (width, gap, crate::ui::palette::hsla(p.focus_ring))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::Palette;

    #[test]
    fn builders_populate_expected_roles_and_live_modes() {
        let b = A11yProps::button("Save").disabled(true);
        assert_eq!(b.role, A11yRole::Button);
        assert_eq!(b.label.as_ref().map(|s| s.as_ref()), Some("Save"));
        assert!(b.disabled);
        assert_eq!(b.live, A11yLive::Off);

        let c = A11yProps::checkbox("Enable", true);
        assert_eq!(c.role, A11yRole::Checkbox);
        assert_eq!(c.checked, Some(true));

        let t = A11yProps::text_input("Password")
            .password(true)
            .invalid(true);
        assert_eq!(t.role, A11yRole::TextInput);
        assert!(t.password && t.invalid);

        let a = A11yProps::alert("Connection failed");
        assert_eq!(a.role, A11yRole::Alert);
        assert_eq!(a.live, A11yLive::Assertive);

        let s = A11yProps::status("Copied");
        assert_eq!(s.role, A11yRole::Status);
        assert_eq!(s.live, A11yLive::Polite);
    }

    #[test]
    fn focus_ring_style_widens_in_high_contrast() {
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let (normal_w, normal_gap, _) = focus_ring_style(&p, false);
        let (hc_w, hc_gap, _) = focus_ring_style(&p.with_high_contrast(), true);
        assert_eq!(normal_w, RING_WIDTH);
        assert!(hc_w > normal_w);
        assert_eq!(normal_gap, RING_GAP);
        assert_eq!(hc_gap, RING_GAP);
    }
}
