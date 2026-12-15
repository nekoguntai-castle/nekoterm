# Implicit-state audit 4 item 6: EC2 Connect with a moved address asks first

- Session: Windows
- Branch: `fix/audit4-ec2-moved-address`
- State: in review
- Started: 2026-12-15
- Replaces: new
- Follows: none
- PR: (not opened yet)

Finding E6. `connect_intent` now returns `ConnectIntent::MovedAddress(AddressUpdate)` when the row's bookmark was found by
instance id and `address_update` says its host differs. The host discovery dialog then shows "Saved bookmark points at
<was>; the instance is now at <host>" with "Update and connect" (the same checked write as "Update address", then opens
the bookmark), "Connect to the saved address" and "Cancel"; Esc dismisses the question first. The decision is the pure
`connect_intent`.

Tests: `connect_on_an_ec2_row_with_a_moved_address_asks_first` (pure; ran on Windows), and the existing
`an_ec2_row_finds_its_bookmark_by_instance_and_offers_the_new_address` now expects the question. Not covered: a gpui test
of the question panel and its buttons (not run here).

## Follow-ups

- <none yet>
