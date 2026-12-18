# Helpers for the bookmark editor's SSH form (source it; needs XI, OUT and the script's tab() and key()).
#
# The form is walked with the keyboard, not with pixel positions. The editor keeps the focused field
# scrolled into view, so nothing here needs to know where on the screen a row is.
#
# These counts are checked by the scripts that use them (e2e-app.sh and e2e-keychain-wait.sh read the saved
# bookmark back from the database: the typed title, host and user, and a saved password).
#
# Tab stops of a NEW SSH bookmark, in order (the order is the layout order; a stop added or removed in
# the editor changes the counts below, and these scripts fail loudly then: the saved host or password
# would be wrong):
#   Title                                            (has the keyboard when the editor opens)
#   Type                                             one stop: the kind segments are a radio group
#   Host, Port, User name
#   Log in with                                      one stop: Automatic / Password / Key file / SSH agent
#   Password (Automatic is the choice for a new bookmark), Show what I type, Key file, Browse
#   Jump host: the picker (only when another SSH bookmark exists; none does in a fresh data
#   directory) and the "Type a host" button
#   then the closed folds: Details, Appearance, Session log, Advanced (each header is one stop and
#   its rows are not reachable until it is opened)
#
# From the Title field to Host: the Type group, then Host.
EDITOR_TABS_TO_HOST=2
editor_tab_to_host() { tab "$EDITOR_TABS_TO_HOST"; }

# From the User name field (keyboard there) to the Password field: the Log in with group, then Password.
EDITOR_TABS_USER_TO_PASSWORD=2
# Type the argument into the Password field. Needs the keyboard in the User name field.
editor_type_password() {
  tab "$EDITOR_TABS_USER_TO_PASSWORD"
  sleep 0.3; $XI type "$1"; sleep 0.3
}

# From the Password field to the Unlock button that the editor shows under the form after a save that
# needs the vault: Show what I type, Key file, Browse, "Type a host" (the Jump host picker is not
# there while no other SSH bookmark exists), the four fold headers (Details, Appearance, Session log,
# Advanced), then Unlock. Return presses it. A data directory that already holds another SSH
# bookmark has the picker too: add one.
EDITOR_TABS_PASSWORD_TO_UNLOCK=9
editor_press_unlock() {
  tab "$EDITOR_TABS_PASSWORD_TO_UNLOCK"
  key Return 0.5
}
