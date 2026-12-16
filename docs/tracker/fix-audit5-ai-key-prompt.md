# Implicit-state audit 5 item 5: AI key source Env never sends without a key; failed turn keeps its prompt

- Session: Windows
- Branch: `fix/audit5-ai-key-prompt`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

G3: with the key source "Environment variable" and the variable unset or blank, the AI panel sent an
unauthenticated request and only the provider's 401 told the user. `env_key_material()` now refuses
(`SendFailure::MissingKey`) naming the variable and pointing to Settings; only `AiKeySource::None`
sends without a key.

G5: a failed or cancelled turn put its prompt back only when the field was empty; if the user had typed
meanwhile the prompt was dropped. `park_failed_prompt()` keeps it in `AiPanel::unsent` instead, shown in
the composer as "Not sent (the field was in use)" with Restore (appends to what is typed, never replaces)
and Discard. Clear (history) also clears them.

Tests: `env_key_missing_sends_nothing_and_names_the_variable` and `failed_turn_prompt_survives_new_typing`
(pure functions, run on Windows; both failed against the unfixed behaviour). The existing gpui test
`failed_and_cancelled_turns_restore_prompt_...` (not run on Windows) arms an empty field, so its
expectations are unchanged. Not covered: rendering of the unsent rows (no gpui test, nothing seen on screen).

## Follow-ups

- The AI settings page does not show whether the variable is currently set.
