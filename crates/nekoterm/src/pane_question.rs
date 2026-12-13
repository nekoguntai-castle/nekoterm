//! A pane's question and where it is shown.
//!
//! The questions a remote pane asks inside itself (a new or changed host key, a password, a key
//! passphrase, a user name, a keyboard-interactive round, a security-key touch the SSH agent waits
//! for, and the disconnect banner with Reconnect / Edit / Close) need a minimum size to be read. The rule (rc.5 #2):
//!
//! * A pane big enough for its question keeps it inside, as before.
//! * A pane too small for it, that is the focused pane (the active pane of the active tab), shows
//!   it as a window-centred dialog that names the pane and its host. The pane gets a highlighted
//!   border meanwhile. The dialog owns the keyboard like the app's other dialogs.
//! * A pane too small for it that is not the focused pane shows a compact "needs you" mark (on its
//!   border, and its tab's attention mark when the tab is in the background). Focusing the pane
//!   brings up the dialog.
//!
//! Where a question is shown is derived every frame from the pane's size and focus, never stored:
//! a pane made big enough while the dialog is open takes its question back inside, a pane made too
//! small sends it to the window. The question itself (its fields, its typed text) is the pane's
//! own and the same object in both places, so a secret typed in the dialog is handled exactly like
//! one typed in the pane.
//!
//! Every question has a [`QuestionId`]. The dialog is for one id: its answers go to that question
//! only ([`routes`]), and when that question is gone (answered or cancelled elsewhere, its
//! connection ended, its pane closed) the dialog closes with a toast ([`closed`]) and never answers
//! anything else.

use std::sync::atomic::{AtomicU64, Ordering};

/// A question's identity for as long as it is open. Never reused within a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QuestionId(u64);

impl QuestionId {
    pub fn alloc() -> QuestionId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        QuestionId(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// What is being asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A host key seen for the first time (Yes / No).
    HostKeyNew,
    /// A host key that is not the one on record (type "yes").
    HostKeyChanged,
    Password,
    Passphrase,
    UserName,
    /// A keyboard-interactive round: the server's own question.
    ServerQuestion,
    /// The SSH agent waits for a touch on a hardware security key (Esc cancels the connection).
    SecurityKeyTouch,
    /// The session is down: Reconnect, Edit and retry, Close.
    Disconnected,
    /// The banner's "Edit and retry" form. Always a window: a banner holds no text field.
    EditRetry,
    /// A changed RDP certificate under review (both fingerprints, Trust or Cancel). Always a
    /// window.
    CertReview,
}

impl Kind {
    /// The dialog's title, before the pane's name. The app's own words.
    pub fn title(self) -> &'static str {
        match self {
            Kind::HostKeyNew => "Trust this host key?",
            Kind::HostKeyChanged => "Host key changed",
            Kind::Password => "Password",
            Kind::Passphrase => "Key passphrase",
            Kind::UserName => "User name",
            Kind::ServerQuestion => "The server asks",
            Kind::SecurityKeyTouch => "Touch your security key",
            Kind::Disconnected => "Disconnected",
            Kind::EditRetry => "Edit and retry",
            Kind::CertReview => "Certificate changed",
        }
    }

    /// A few words for the compact mark inside a pane that is too small for the question.
    pub fn short(self) -> &'static str {
        match self {
            Kind::HostKeyNew => "Host key question",
            Kind::HostKeyChanged => "Host key changed",
            Kind::Password => "Password needed",
            Kind::Passphrase => "Key passphrase needed",
            Kind::UserName => "User name needed",
            Kind::ServerQuestion => "The server asks a question",
            Kind::SecurityKeyTouch => "Security key touch needed",
            Kind::Disconnected => "Disconnected",
            Kind::EditRetry => "Edit and retry",
            Kind::CertReview => "Certificate changed",
        }
    }

    /// What Esc does in the dialog: the question's own cancel or No. A host-key question is refused
    /// (in the pane Esc does nothing to a changed key, because the Esc that brings the keyboard back
    /// from the sidebar must not refuse it; the dialog owns the keyboard, so that Esc cannot happen
    /// there). The disconnect banner is set aside ("not now"): the pane keeps its mark and a click
    /// on it brings the banner back; with the edit form open, Esc goes back to the banner first.
    pub fn esc(self) -> Esc {
        match self {
            Kind::HostKeyNew | Kind::HostKeyChanged => Esc::Refuse,
            Kind::Password
            | Kind::Passphrase
            | Kind::UserName
            | Kind::ServerQuestion
            | Kind::SecurityKeyTouch
            | Kind::EditRetry
            | Kind::CertReview => Esc::Cancel,
            Kind::Disconnected => Esc::NotNow,
        }
    }
}

/// What Esc means in the dialog (see [`Kind::esc`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Esc {
    Refuse,
    Cancel,
    NotNow,
}

/// What a pane says about its open question. Holds no text of the question and nothing typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: QuestionId,
    pub kind: Kind,
    /// The pane is big enough to show it inside.
    pub fits: bool,
    /// The user set the question aside with Esc (the disconnect banner only): it is not brought
    /// back to the window until the user clicks the pane's mark.
    pub set_aside: bool,
}

/// Where a question is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Inside the pane, as it always was.
    InPane,
    /// In a window-centred dialog; the pane's border is highlighted.
    Window,
    /// A compact "needs you" mark in the pane (and on its border).
    Mark,
}

/// The rule. `focused`: the pane is the active pane of the active tab. `keyboard_in_panes`: the
/// user is not typing in the quick-connect bar or the sidebar (a question never takes the keyboard
/// from those: it waits as a mark until the user goes back to the pane, like an in-pane prompt
/// that arrives then, `Root::pane_wants_focus`).
pub fn place_with(q: &Question, focused: bool, keyboard_in_panes: bool) -> Place {
    if q.fits {
        Place::InPane
    } else if focused && keyboard_in_panes && !q.set_aside {
        Place::Window
    } else {
        Place::Mark
    }
}

/// Does the pane show the "needs you" sign (its border, and its tab's attention mark when the tab
/// is in the background)? A question too small for its pane always does. A security-key touch does
/// even when it fits: unlike a prompt it does not hold the keyboard (`has_prompt`), so nothing else
/// would tell the user that a pane they are not looking at waits for the key (audit 2 L6).
pub fn needs_you(q: &Question) -> bool {
    !q.fits || q.kind == Kind::SecurityKeyTouch
}

/// What a key typed in a pane does while its banner is set aside ("not now" in the dialog).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneKey {
    /// No banner is on screen: the key acts on nothing and brings the banner (or its dialog) back.
    BringBack,
    /// As usual.
    Normal,
}

pub fn pane_key(set_aside: bool, key: &str) -> PaneKey {
    let modifier = matches!(
        key,
        "shift" | "control" | "alt" | "platform" | "function" | "capslock"
    );
    if set_aside && !modifier {
        PaneKey::BringBack
    } else {
        PaneKey::Normal
    }
}

/// May an answer given in the dialog for `dialog` be applied? Only to that very question.
pub fn routes(dialog: QuestionId, current: Option<QuestionId>) -> bool {
    current == Some(dialog)
}

/// Why the dialog for a question closed without the user answering it there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
    /// Its pane was closed.
    PaneClosed,
    /// The question is no longer open: answered or cancelled in another way, or its connection
    /// ended.
    Withdrawn,
}

impl Gone {
    /// The toast, naming the pane (`pane`: "pane 2, user@host").
    pub fn message(self, pane: &str) -> String {
        match self {
            Gone::PaneClosed => {
                format!("The question for {pane} closed with its pane. Nothing was answered.")
            }
            Gone::Withdrawn => format!(
                "The question for {pane} is no longer open (its connection ended, or it was answered or cancelled elsewhere). Nothing was answered from the dialog."
            ),
        }
    }
}

/// What a pane records as answered, for [`closed`]: the last prompt or banner question the user
/// answered or cancelled themselves, and apart from it the last security-key touch that ended
/// (touched at the key, refused or timed out by the agent, or cancelled). Two slots, so a touch
/// that ends never overwrites a prompt or banner the user just answered (audit 2 L6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Answered {
    pub question: Option<QuestionId>,
    pub touch: Option<QuestionId>,
}

impl Answered {
    /// Only a prompt or banner record (the views that never wait for a touch).
    pub fn of_question(question: Option<QuestionId>) -> Answered {
        Answered {
            question,
            touch: None,
        }
    }

    pub fn contains(&self, id: QuestionId) -> bool {
        self.question == Some(id) || self.touch == Some(id)
    }
}

/// The dialog showed question `shown`; it shows something else now (another question, or none).
/// `pane_alive`: the pane still exists. `current`: the pane's open question now. `answered`: what
/// that pane records as answered ([`Answered`]). A toast is due when the question went away by
/// itself; none when it was answered, or when it is still open (it moved back into a pane that
/// grew, or the pane lost the focus).
pub fn closed(
    shown: QuestionId,
    pane_alive: bool,
    current: Option<QuestionId>,
    answered: Answered,
) -> Option<Gone> {
    if !pane_alive {
        Some(Gone::PaneClosed)
    } else if current == Some(shown) || answered.contains(shown) {
        None
    } else {
        Some(Gone::Withdrawn)
    }
}

/// How the dialog names a pane: "pane 3, user@host" in a tab with several panes, "tab 2, user@host"
/// for a tab's only pane. `label` is the pane's stable label (`tab_label::pane_label`), already
/// sanitised; it is cut to a readable length here.
pub fn pane_name(tab: usize, pane: usize, panes: usize, label: &str) -> String {
    const MAX: usize = 48;
    let label: String = if label.chars().count() > MAX {
        let mut s: String = label.chars().take(MAX - 1).collect();
        s.push('\u{2026}');
        s
    } else {
        label.to_string()
    };
    if panes > 1 {
        format!("pane {pane}, {label}")
    } else {
        format!("tab {tab}, {label}")
    }
}

/// The dialog's title: "Trust this host key? · pane 3, user@host".
pub fn dialog_title(kind: Kind, name: &str) -> String {
    format!("{} \u{00b7} {name}", kind.title())
}

// ------------------------------------------------------------------ the fit rule

/// One row of a question's layout, as the fit rule sees it.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// Text that wraps between words: its length and its longest word, in characters.
    Text { chars: usize, word: usize },
    /// One answer field.
    Field,
    /// Pieces that stay whole and wrap as whole pieces (buttons, a label with its field): each is
    /// some characters of text plus fixed pixels (padding, borders, a field's box).
    Pieces(Vec<(usize, f32)>),
}

impl Row {
    /// A text row for `s`.
    pub fn text(s: &str) -> Row {
        Row::Text {
            chars: s.chars().count(),
            word: s
                .split_whitespace()
                .map(|w| w.chars().count())
                .max()
                .unwrap_or(0),
        }
    }
}

/// The box a question is drawn in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    /// Padding plus border, both sides together: (horizontal, vertical).
    pub pad: (f32, f32),
    /// Space between rows.
    pub gap: f32,
    /// Space kept free between the box and the pane's edge, each side.
    pub margin: f32,
    /// The box is never wider than this.
    pub max_w: f32,
    /// Height of a button row line (buttons have their own padding).
    pub piece_h: f32,
}

/// The centred box of a password / host-key question (`SshView::prompt_card`: `p_4`, a 1 or 2 px
/// border, `gap_1`, 640 px at most; the app's buttons are at least 26 px high).
pub const PROMPT_FRAME: Frame = Frame {
    pad: (36.0, 36.0),
    gap: 4.0,
    margin: 8.0,
    max_w: 640.0,
    piece_h: 30.0,
};

/// The disconnect banner (`banner::down_banner`): the pane's full width at the bottom, `px_3`, `py_1`,
/// a 1 px top border, 3 px between rows; its buttons are a line high plus 4 px.
pub const BANNER_FRAME: Frame = Frame {
    pad: (24.0, 9.0),
    gap: 3.0,
    margin: 0.0,
    max_w: f32::INFINITY,
    piece_h: 0.0,
};

/// A question's layout.
#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub frame: Frame,
    pub rows: Vec<Row>,
}

/// Text is never narrower than this many characters: below that a sentence becomes a column of
/// words, which is not readable.
pub const MIN_LINE_CHARS: usize = 28;
/// A word longer than this may break inside (a long path, a URL); shorter ones (a fingerprint is
/// 50) must fit on a line.
pub const MAX_UNBROKEN_CHARS: usize = 64;
/// The answer field's least width (`text_field::MIN_FIELD_WIDTH`) and its height (13 px text, 3 px
/// padding, a border).
pub const FIELD_W: f32 = crate::ui::text_field::MIN_FIELD_WIDTH;
pub const FIELD_H: f32 = 30.0;

/// Character width and line height of the question's text at `font_size` (the terminal's font, which
/// is monospace: 0.6 em is a generous width for common monospace fonts; gpui's default line height is
/// the golden ratio, about 1.618 em).
pub fn metrics(font_size: f32) -> (f32, f32) {
    let fs = font_size.max(1.0);
    (fs * 0.6, fs * 1.618)
}

/// Wrapping is between words, so a wrapped line holds a little less than the width allows.
const WRAP_SLACK: f32 = 1.12;

fn piece_w((chars, extra): (usize, f32), cw: f32) -> f32 {
    chars as f32 * cw + extra
}

/// The narrowest box (padding included) that shows `shape` readably.
pub fn min_width(shape: &Shape, font_size: f32) -> f32 {
    let (cw, _) = metrics(font_size);
    let mut w = MIN_LINE_CHARS as f32 * cw;
    for r in &shape.rows {
        let need = match r {
            Row::Text { word, .. } => (*word).min(MAX_UNBROKEN_CHARS) as f32 * cw,
            Row::Field => FIELD_W,
            Row::Pieces(ps) => ps.iter().map(|p| piece_w(*p, cw)).fold(0.0_f32, f32::max),
        };
        w = w.max(need);
    }
    w + shape.frame.pad.0
}

/// The height of `shape` drawn in a box `box_w` wide (padding included).
pub fn height(shape: &Shape, font_size: f32, box_w: f32) -> f32 {
    let (cw, lh) = metrics(font_size);
    let text_w = (box_w - shape.frame.pad.0).max(cw);
    let f = &shape.frame;
    let mut h = f.pad.1;
    for (i, r) in shape.rows.iter().enumerate() {
        if i > 0 {
            h += f.gap;
        }
        h += match r {
            Row::Text { chars, .. } => {
                let lines = ((*chars as f32 * cw * WRAP_SLACK) / text_w).ceil().max(1.0);
                lines * lh
            }
            Row::Field => FIELD_H,
            Row::Pieces(ps) => {
                // Whole pieces fill a line left to right with 8 px between them, then wrap.
                let mut lines = 1.0_f32;
                let mut x = 0.0_f32;
                for p in ps {
                    let w = piece_w(*p, cw);
                    if x > 0.0 && x + 8.0 + w > text_w {
                        lines += 1.0;
                        x = w;
                    } else {
                        x += if x > 0.0 { 8.0 } else { 0.0 } + w;
                    }
                }
                let line = f.piece_h.max(lh + 4.0);
                lines * line + (lines - 1.0) * 6.0
            }
        };
    }
    h
}

/// Does a pane of `pane_w` x `pane_h` logical pixels show `shape` readably at `font_size`? It must
/// be at least [`min_width`] wide (inside its margins), and the question, laid out in the width it
/// gets there, must not be taller than the pane.
pub fn fits(shape: &Shape, font_size: f32, pane_w: f32, pane_h: f32) -> bool {
    let f = &shape.frame;
    let avail_w = (pane_w - 2.0 * f.margin).min(f.max_w);
    let avail_h = pane_h - 2.0 * f.margin;
    avail_w >= min_width(shape, font_size) && height(shape, font_size, avail_w) <= avail_h
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f32 = 14.0;

    /// The new-host-key question as `SshView` lays it out (`prompt_shape`), for a typical host.
    fn new_host_key() -> Shape {
        Shape {
            frame: PROMPT_FRAME,
            rows: vec![
                Row::text("NekoTerm  Unknown host 127.0.0.1:2201"),
                Row::text("The authenticity of this host cannot be established."),
                Row::text("ssh-ed25519 key fingerprint:"),
                Row::text("SHA256:Cq1n2Wbq6rXxB7Q0m5h8mQfGx3jYt5w9b2b8aH1kZ0c"),
                Row::text("No credentials were sent to this host."),
                Row::text("Trust this host and remember it in known_hosts?"),
                Row::text("Y or Enter for Yes, N or Esc for No."),
                Row::Pieces(vec![(3, 26.0), (2, 26.0)]),
            ],
        }
    }

    fn changed_host_key() -> Shape {
        Shape {
            frame: PROMPT_FRAME,
            rows: vec![
                Row::text("NekoTerm  WARNING: HOST KEY CHANGED for 127.0.0.1:2201"),
                Row::text("The ssh-ed25519 host key is not the one on record."),
                Row::text("Someone may be intercepting the connection (man-in-the-middle),"),
                Row::text("or the server was reinstalled. No credentials were sent."),
                Row::text("New fingerprint: SHA256:Cq1n2Wbq6rXxB7Q0m5h8mQfGx3jYt5w9b2b8aH1kZ0c"),
                Row::text(
                    "Recorded (line 1): ssh-ed25519 SHA256:Zz1n2Wbq6rXxB7Q0m5h8mQfGx3jYt5w9b2b8aH1kZ0c",
                ),
                Row::text(
                    "Type yes only if you know why the key changed; it will replace the old one.",
                ),
                Row::text("Your answer"),
                Row::Field,
                Row::text(
                    "Type yes then Enter to trust the new key, or no then Enter (or the Refuse button) to refuse. Esc does nothing here.",
                ),
                Row::Pieces(vec![(6, 26.0)]),
            ],
        }
    }

    fn password() -> Shape {
        Shape {
            frame: PROMPT_FRAME,
            rows: vec![
                Row::text("NekoTerm  Password for tester@127.0.0.1:2201"),
                Row::text("Password"),
                Row::Field,
                Row::text("Enter to confirm, Esc to cancel"),
            ],
        }
    }

    fn banner() -> Shape {
        Shape {
            frame: BANNER_FRAME,
            rows: vec![
                Row::text("The connection was lost: the server closed it"),
                Row::Pieces(vec![
                    (25, 18.0), // "R  Reconnect to 127.0.0.1:2201"
                    (17, 18.0), // "E  Edit and retry"
                    (8, 18.0),  // "C  Close"
                ]),
            ],
        }
    }

    // The windows of the end-to-end scripts are 1280 x 800 with a sidebar of about 265 px, so the
    // content area is about 1015 x 770; their splits make panes of about half of that.
    const FULL: (f32, f32) = (1015.0, 770.0);
    const HALF_W: (f32, f32) = (505.0, 770.0);
    const HALF_H: (f32, f32) = (1015.0, 383.0);
    const QUARTER: (f32, f32) = (505.0, 383.0);

    #[test]
    fn a_normal_pane_keeps_every_question_inside() {
        // The end-to-end scripts answer these prompts in panes of these sizes: they must stay in the
        // pane, as before.
        for (name, s) in [
            ("new host key", new_host_key()),
            ("password", password()),
            ("banner", banner()),
        ] {
            for (w, h) in [FULL, HALF_W, HALF_H, QUARTER] {
                assert!(fits(&s, FS, w, h), "{name} at {w}x{h}");
            }
        }
        // The changed-key warning is long: a full pane or a side-by-side half keeps it; a half-height
        // pane is too short for it (no script answers it in a split).
        let c = changed_host_key();
        assert!(!fits(&c, FS, HALF_H.0, HALF_H.1));
        for (w, h) in [FULL, HALF_W] {
            assert!(fits(&c, FS, w, h), "changed host key at {w}x{h}");
        }
    }

    #[test]
    fn a_small_pane_sends_each_question_to_the_window() {
        // Four panes side by side, or a short strip: too small for any question.
        for (name, s) in [
            ("new host key", new_host_key()),
            ("changed host key", changed_host_key()),
            ("password", password()),
            ("banner", banner()),
        ] {
            assert!(!fits(&s, FS, 150.0, 770.0), "{name}: too narrow");
            assert!(!fits(&s, FS, 1015.0, 40.0), "{name}: too short");
        }
    }

    #[test]
    fn each_kind_has_its_own_minimum_from_its_own_layout() {
        // A fingerprint must stay on one line: the host-key question needs more width than a password.
        let pw = min_width(&password(), FS);
        let hk = min_width(&new_host_key(), FS);
        assert!(hk > pw, "host key {hk} > password {pw}");
        let (cw, _) = metrics(FS);
        assert!(
            hk >= 50.0 * cw,
            "a 50-character fingerprint fits on one line"
        );
        // The changed-key question is much taller than the password question at the same width.
        assert!(height(&changed_host_key(), FS, 480.0) > 2.0 * height(&password(), FS, 480.0));
        // A pane between the two heights fits the password and not the changed key.
        let h = height(&password(), FS, 489.0) + 40.0;
        assert!(fits(&password(), FS, 505.0, h));
        assert!(!fits(&changed_host_key(), FS, 505.0, h));
        // The banner is a strip, not a box: a short wide pane fits it, not the host-key box.
        assert!(fits(&banner(), FS, 900.0, 120.0));
        assert!(!fits(&new_host_key(), FS, 900.0, 120.0));
    }

    #[test]
    fn a_bigger_font_needs_a_bigger_pane() {
        let s = new_host_key();
        assert!(fits(&s, 14.0, 505.0, 383.0));
        assert!(!fits(&s, 24.0, 505.0, 383.0));
        assert!(min_width(&s, 24.0) > min_width(&s, 14.0));
    }

    #[test]
    fn pieces_wrap_as_whole_pieces() {
        let s = banner();
        let wide = height(&s, FS, 1000.0);
        let narrow = height(&s, FS, 300.0);
        assert!(narrow > wide, "the buttons wrap onto more lines");
        // Never narrower than the widest button.
        let (cw, _) = metrics(FS);
        assert!(min_width(&s, FS) >= 25.0 * cw + 18.0 + BANNER_FRAME.pad.0);
    }

    #[test]
    fn a_very_long_word_does_not_demand_a_huge_pane() {
        let s = Shape {
            frame: PROMPT_FRAME,
            rows: vec![Row::text(&"x".repeat(400))],
        };
        let (cw, _) = metrics(FS);
        assert!(min_width(&s, FS) <= MAX_UNBROKEN_CHARS as f32 * cw + PROMPT_FRAME.pad.0 + 0.5);
    }

    fn q(fits: bool, set_aside: bool) -> Question {
        Question {
            id: QuestionId::alloc(),
            kind: Kind::Password,
            fits,
            set_aside,
        }
    }

    fn place(q: &Question, focused: bool) -> Place {
        place_with(q, focused, true)
    }

    #[test]
    fn only_the_focused_pane_takes_over_the_window() {
        // (fits, set aside, focused) -> place
        assert_eq!(place(&q(true, false), true), Place::InPane);
        assert_eq!(place(&q(true, false), false), Place::InPane);
        assert_eq!(place(&q(false, false), true), Place::Window);
        assert_eq!(
            place(&q(false, false), false),
            Place::Mark,
            "an unfocused small pane shows its mark and does not take the window"
        );
        assert_eq!(place(&q(false, true), true), Place::Mark);
        assert_eq!(place(&q(true, true), true), Place::InPane);
    }

    #[test]
    fn answers_go_only_to_the_question_the_dialog_was_opened_for() {
        let a = QuestionId::alloc();
        let b = QuestionId::alloc();
        assert_ne!(a, b, "ids are never reused");
        assert!(routes(a, Some(a)));
        assert!(!routes(a, Some(b)), "a newer question of the same pane");
        assert!(!routes(a, None), "no question any more");
    }

    #[test]
    fn a_stale_question_closes_the_dialog_with_a_toast() {
        let a = QuestionId::alloc();
        let b = QuestionId::alloc();
        let none = Answered::default();
        let ans = |id| Answered::of_question(Some(id));
        assert_eq!(closed(a, false, None, none), Some(Gone::PaneClosed));
        assert_eq!(
            closed(a, false, None, ans(a)),
            Some(Gone::PaneClosed),
            "a closed pane always says so"
        );
        assert_eq!(closed(a, true, None, none), Some(Gone::Withdrawn));
        assert_eq!(
            closed(a, true, Some(b), none),
            Some(Gone::Withdrawn),
            "a new question in its place is not the one the dialog showed"
        );
        assert_eq!(closed(a, true, None, ans(a)), None, "the user answered it");
        assert_eq!(
            closed(a, true, Some(b), ans(a)),
            None,
            "answered, and the next question (a retry) came"
        );
        assert_eq!(
            closed(a, true, Some(a), none),
            None,
            "still open: moved back into the pane, or the pane lost the focus"
        );
        let m = Gone::Withdrawn.message("pane 2, tester@host");
        assert!(m.contains("pane 2, tester@host") && m.contains("Nothing was answered"));
    }

    /// Audit 2 L6 review: a touch that ends is recorded apart from the banner or prompt the user
    /// answered, so neither dialog closes with the "no longer open" toast because of the other.
    #[test]
    fn a_touch_ending_never_hides_the_answer_to_a_banner() {
        let banner = QuestionId::alloc();
        let touch = QuestionId::alloc();
        let both = Answered {
            question: Some(banner),
            touch: Some(touch),
        };
        assert_eq!(
            closed(banner, true, None, both),
            None,
            "the banner was answered"
        );
        assert_eq!(closed(touch, true, None, both), None, "the touch ended");
        let other = QuestionId::alloc();
        assert_eq!(closed(other, true, None, both), Some(Gone::Withdrawn));
    }

    #[test]
    fn the_dialog_names_the_pane_and_its_host() {
        assert_eq!(
            dialog_title(Kind::HostKeyNew, &pane_name(1, 3, 3, "user@host")),
            "Trust this host key? \u{00b7} pane 3, user@host"
        );
        assert_eq!(pane_name(2, 1, 1, "user@host"), "tab 2, user@host");
        let long = "a".repeat(200);
        let n = pane_name(1, 1, 2, &long);
        assert!(n.chars().count() < 70 && n.ends_with('\u{2026}'));
        for k in [
            Kind::HostKeyNew,
            Kind::HostKeyChanged,
            Kind::Password,
            Kind::Passphrase,
            Kind::UserName,
            Kind::ServerQuestion,
            Kind::SecurityKeyTouch,
            Kind::Disconnected,
        ] {
            assert!(!k.title().is_empty() && !k.short().is_empty());
        }
    }

    #[test]
    fn esc_is_the_questions_own_cancel_or_no() {
        assert_eq!(Kind::HostKeyNew.esc(), Esc::Refuse);
        assert_eq!(Kind::HostKeyChanged.esc(), Esc::Refuse);
        for k in [
            Kind::Password,
            Kind::Passphrase,
            Kind::UserName,
            Kind::ServerQuestion,
        ] {
            assert_eq!(k.esc(), Esc::Cancel, "{k:?}");
        }
        assert_eq!(Kind::Disconnected.esc(), Esc::NotNow);
    }

    /// Audit 2 L6: a pane waiting for a security-key touch asks for the user even when the wait
    /// fits inside it (a touch is not a prompt that holds the keyboard, so `has_prompt` does not
    /// mark it): its border and its tab's attention mark come from this. Esc cancels it.
    #[test]
    fn a_security_key_touch_marks_its_pane_even_when_it_fits() {
        let touch = |fits| Question {
            id: QuestionId::alloc(),
            kind: Kind::SecurityKeyTouch,
            fits,
            set_aside: false,
        };
        assert!(needs_you(&touch(true)), "a fitting touch wait still marks");
        assert!(needs_you(&touch(false)));
        // The other kinds are as before: marked only when too small (a prompt marks through
        // `has_prompt`, the banner is not a call for attention).
        for kind in [Kind::Password, Kind::HostKeyNew, Kind::Disconnected] {
            let q = Question {
                id: QuestionId::alloc(),
                kind,
                fits: true,
                set_aside: false,
            };
            assert!(!needs_you(&q), "{kind:?}");
            assert!(needs_you(&Question { fits: false, ..q }), "{kind:?}");
        }
        assert_eq!(Kind::SecurityKeyTouch.esc(), Esc::Cancel);
        assert!(!Kind::SecurityKeyTouch.title().is_empty());
        assert!(!Kind::SecurityKeyTouch.short().is_empty());
        // The banner's windows: Esc is their own Cancel, and they have names of their own.
        for kind in [Kind::EditRetry, Kind::CertReview] {
            assert_eq!(kind.esc(), Esc::Cancel, "{kind:?}");
            assert_ne!(kind.title(), Kind::Disconnected.title(), "{kind:?}");
            assert!(!kind.short().is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn a_key_in_a_pane_whose_banner_was_set_aside_only_brings_it_back() {
        // Review F2: after Esc ("not now") no banner is on screen, so R, E, C and Enter must not
        // act on it: any key brings the banner (or its dialog) back instead.
        for key in ["r", "e", "c", "enter", "x"] {
            assert_eq!(pane_key(true, key), PaneKey::BringBack, "{key}");
        }
        assert_eq!(pane_key(false, "r"), PaneKey::Normal);
        // A modifier key alone is not a press of its own.
        assert_eq!(pane_key(true, "shift"), PaneKey::Normal);
    }

    #[test]
    fn a_question_waits_as_a_mark_while_the_keyboard_is_elsewhere() {
        // Review F1: the focused pane's question takes the window only while the keyboard is in
        // the panes (not in the quick-connect bar or the sidebar).
        let small = q(false, false);
        assert_eq!(place_with(&small, true, true), Place::Window);
        assert_eq!(place_with(&small, true, false), Place::Mark);
        assert_eq!(place_with(&q(true, false), true, false), Place::InPane);
    }

    #[test]
    fn what_a_pane_reports_about_its_question_holds_no_text() {
        // The root and the dialog title see only the id, the kind and the fit: never a prompt's text
        // or anything typed into it (secrets stay in the pane's own masked field).
        let q = Question {
            id: QuestionId::alloc(),
            kind: Kind::Password,
            fits: false,
            set_aside: false,
        };
        let shown = format!("{q:?}");
        assert!(shown.starts_with("Question { id: QuestionId("));
        assert!(!shown.contains('"'), "no string inside: {shown}");
    }
}
