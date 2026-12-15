# Implicit-state audit 4 item 6: EC2 Connect with a moved address asks first

- Session: Windows
- Branch: `fix/audit4-ec2-moved-address`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Finding E6. `connect_intent` now returns `ConnectIntent::MovedAddress(AddressUpdate)` when the row's bookmark was found by
instance id and `address_update` says its host differs. The host discovery dialog then shows `Saved bookmark <title>
(<instance>) points at <was>; the instance is now at <host>` with "Update and connect" (the same checked write as "Update
address", then opens the bookmark), "Connect to the saved address" and "Cancel". Esc dismisses the question first, and
closes the dialog on the next press. The decision is the pure `connect_intent`.

The question is a copy taken at the click, so it is re-checked (`moved_ask_still_holds`) whenever the listing or the
saved bookmarks change, and dropped when no listed row of that instance still gives the same change (row gone, bookmark
deleted, renamed, edited or already updated, instance moved again). Unrelated changes leave it. A failed "Update and
connect" puts the question back.

Tests: pure `connect_on_an_ec2_row_with_a_moved_address_asks_first`,
`the_moved_address_question_is_kept_only_while_it_still_holds` (ran on Windows); Linux-only gpui test
`the_moved_address_question_is_asked_dismissed_and_answered` (Connect asks and emits nothing, Esc twice, failed and
successful finish of "Update and connect"; not run on Windows, checked by eye for clippy). Not covered: the buttons'
clicks themselves.

## Follow-ups

- "Update and connect" opens the bookmark by id after the write, not by the written host: a sync that edits the bookmark
  between the write and the open could change the target. The window is the length of one event turn; not closed here.
