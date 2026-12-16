# Implicit-state audit 5 item 5: AI key source Env never sends without a key; failed turn keeps its prompt

- Session: Windows
- Branch: `fix/audit5-ai-key-prompt`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

G3: with the key source "Environment variable" and the variable unset, empty or not Unicode, the AI panel sent
an unauthenticated request and only the provider's 401 told the user. `env_key_material()` now refuses
(`SendFailure::MissingKey`) with a message that names the variable (a separate wording for unset, empty and
not-Unicode) and points to Settings. `execute_send` checks it synchronously next to the Vault check, so the
prompt stays in the field; the background check stays as well. A blank saved (leased) key is refused the same
way. Only `AiKeySource::None` sends without a key.

G5: a failed or cancelled turn put its prompt back only when the field was empty; if the user had typed
meanwhile the prompt was dropped. `park_failed_prompt()` keeps it in `AiPanel::unsent` instead (at most 5; the
oldest is dropped with a line saying so), shown in the composer as "Not sent (the field was in use)" with
Restore (appends to what is typed, never replaces it) and Discard. Clear (history) also clears them.

Tests: `env_key_missing_sends_nothing_and_names_the_variable`, `failed_turn_prompt_survives_new_typing` and
`the_unsent_list_is_capped_and_says_the_oldest_went` are new pure tests (they ran on Windows; before the fix the
functions did not exist, so the tests did not compile; a stub of the old behaviour made the first two fail).
The gpui test `a_failed_or_cancelled_turn_keeps_its_prompt_when_the_field_is_in_use` (failed turn, cancel,
Restore, Clear) is `cfg(not(windows))` and was not run here. Not covered: rendering of the unsent rows.

## Follow-ups

- The AI settings page does not show whether the variable is currently set.