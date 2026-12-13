# Notice cards: the card holds its buttons when its text wraps

- Session: Windows
- Branch: `fix/restored-card-fit`
- State: in review
- Started: 2026-12-13
- Replaces: new (owner's rc testing: the Reconnect button of a restored tab hung out of the bottom of its card)
- Follows: none
- PR: <number>

The Reconnect, restored session and unavailable placeholders are one bordered card. When the
card's text wrapped, the card was laid out as if it were one line, so the buttons hung out of
the bottom edge. Regression test: `notice_view::layout_tests` (gpui, Linux CI).

## Follow-ups

- <none yet>
