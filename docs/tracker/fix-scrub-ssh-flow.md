# Bug scrub PR 7: SSH flow control (A-6, A-7)

- Session: Windows
- Branch: `fix/scrub-ssh-flow`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

A-6: the flow queue now (review round 2: alternating data and stderr items are packed into one buffer once the queue holds 2048 items, stderr merges in place, and a drop guard ends the pipe if the drain task panics) drops empty data and extended-data items, merges small extended data
like data, and queues exit status, exit signal and EOF once each, so a server cannot make the
queue much larger than its window. A-7: window credit is sent from its own task, so the drain
task keeps emptying russh's channel queue while a credit send waits on the connection's command
queue. No change to the vendored russh patch.

Tests (`ssh::flow::tests`): `a_hostile_flood_of_tiny_or_empty_items_cannot_grow_the_queue`,
`repeated_exit_and_eof_messages_are_queued_once`,
`the_drain_keeps_reading_while_a_window_credit_cannot_be_sent`.

## Follow-ups

- A real russh loopback saturating-duplex test was not written (not deterministic enough); the
  A-7 test checks the drain-keeps-reading property against a stalled credit sink instead.
