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
#   Type                                             one stop: the four kind segments are a radio group
#   Host, Port, User name
#   Group, Profile, the colour swatches (one stop: a radio group), the colour field,
#   the environment label segments (one stop), Description, Tags
#   Authentication (a fold header, open for a new bookmark), then its rows:
#     three methods, each a check box and two arrow buttons (9 stops), Key file, Browse, Certificate,
#     Browse, the agent check box, Agent socket
#   Saved passwords (a fold header, closed), then once opened: Password, Key passphrase, Show what I type
#   Jump hosts (a fold header), Proxy, ...
#
# From the Title field to Host: the Type group, then Host.
EDITOR_TABS_TO_HOST=2
editor_tab_to_host() { tab "$EDITOR_TABS_TO_HOST"; }

# From the User name field (keyboard there) to the Saved passwords header.
EDITOR_TABS_USER_TO_PASSWORDS=24
# Open the Saved passwords section and type the argument into the Password field. Needs the keyboard
# in the User name field.
editor_type_password() {
  tab "$EDITOR_TABS_USER_TO_PASSWORDS"
  key Return 0.5   # opens the section (the header is a button)
  key Tab 0.4      # to Password
  sleep 0.3; $XI type "$1"; sleep 0.3
}
