# Mutation check of the SFTP engine

The randomised test (`tests/sftp_random.rs`) is only worth what it can see. This directory
holds the check that it sees: each mutation breaks one rule of the engine on purpose, and the
test has to fail on it (or a named regression or unit test has to, where the break is a window
too narrow for random scheduling to hit). A mutation that survives 150 seeds and every named test
means the tests (or the rule) are weaker than they claim. Not part of CI: it rebuilds the crate
once per mutation.

```
tests/mutation/run.sh                              # every mutation, 150 seeds each
SEEDS=300 tests/mutation/run.sh f4_finished_by_size_only x1_replace_by_removing_first
UNIT=1 tests/mutation/run.sh x3_no_drain           # also run the unit and regression tests
python3 tests/mutation/mutate.py list              # what each one breaks
```

`mutate.py apply NAME` edits one source file (exact text, which must occur exactly once, so a
refactoring or a reformatting that moves the code makes the mutation fail loudly; a few
mutations are two edits at once); `restore` puts the original back from `.backup/`. `run.sh`
restores on exit and Ctrl-C, but do not run it on a tree whose uncommitted edits you cannot
afford to lose track of: commit first.

What is in the set (the engine writes every file to a temporary name and publishes it by rename;
there is no in-place mode, no `Resume` policy and no backup-aside replace, so the mutations of those
are gone). The rules the reduced engine relies on, and the mutation of each:

* publishing never replaces a file nobody decided about: `x2` (local), `x7` (remote), and
  `x8`/`x9` for replacing only the file the answer was about;
* a server without `posix-rename` refuses to replace an existing file, leaves the original, and
  removes the temporary file it would never publish: `x1`, `x6`;
* `Finished` is honoured only by the name that was written and the stamp the file had: `m2`, `f2`, `f4`;
* a remembered conflict answer is not reused when what it was about changed: `f3`;
* a clean-up waits for in-flight local work: `x3`; a superseded temporary file is swept: `x4`;
  a publish whose answer was lost is recognised: `x5`, `n1`, `n4`;
* the user's file under Skip is never replaced: `m6`; `CleanedUp` is announced after the clean-up: `m3`;
* only our own temporary file is continued, or removed: `r1` to `r4`, `n5`.

| name | breaks | randomised test, 150 seeds from 1 (seeds that failed) | also caught by (`UNIT=1`: the lib unit tests and the regression tests; at most four are listed per run) |
|---|---|---|---|
| `m2_no_revalidate` | Finished is honoured with no look at the destination | 28 | `finding10_a_partial_of_a_different_source_is_not_continued`; `item4_a_resumed_tree_notices_a_finished_file_that_was_deleted` |
| `m3_early_cleanedup` | CleanedUp is announced before the clean-up is done | 85 | `item3_a_new_run_after_a_cancel_is_ordered_after_the_cleanup` |
| `m6_skip_overwrites` | the Skip policy overwrites the user's file | 16 | `a_server_without_posix_rename_refuses_to_replace_and_touches_nothing` |
| `f2_finished_by_requested_name` | F2: Finished records the requested name, not the one that was written | 56 | `f2_rename_tree_resume_does_not_copy_finished_files_again` |
| `f3_decision_not_revalidated` | F3: a remembered conflict answer is reused whatever is at the destination now | 4 | `f3_a_remembered_keep_both_name_is_free_or_another_is_chosen`; `f3_an_overwrite_answer_is_not_reused_for_another_file`; `a_remote_file_that_changed_since_the_answer_is_not_replaced` |
| `f4_finished_by_size_only` | F4: Finished is checked by size only (no modification time, no identity) | 13 | `f4_a_different_remote_file_of_the_same_size_is_not_finished` |
| `r1_resume_without_tail_check` | our temporary file is continued without comparing its tail with the source | 0 | `a_temporary_file_with_a_changed_tail_is_started_again` |
| `r2_resume_without_identity` | a file at our temporary name is continued whatever its identity (a replaced file with the right tail); both the look before and the check on the open handle are removed, either one alone is covered by the other | 0 | `a_replaced_temporary_file_with_the_right_tail_is_not_continued` |
| `r3_resume_any_temp` | a remote temporary file is continued even when the ledger has no entry for it (left by an earlier run, or another ledger) | 0 | `a_temporary_file_of_another_ledger_is_not_continued` |
| `r4_cleanup_ignores_identity` | the clean-up removes whatever regular file is at our temporary name, not only the file it made | 0 | `partial::tests::a_file_that_is_not_the_one_we_made_is_not_removed` |
| `x4_superseded_forgotten` | an entry replaced by the entry of another file leaks its temporary file | 38 | `partial::tests::a_replaced_entry_leaves_its_partial_file_to_the_cleanup`; `a_temp_file_of_an_earlier_source_version_is_not_leaked`; `f3_a_remembered_keep_both_name_is_free_or_another_is_chosen` |
| `x1_replace_by_removing_first` | a server without posix-rename replaces by removing the original first (a lost connection between the steps loses it) | 11 | `a_server_without_posix_rename_refuses_to_replace_and_touches_nothing` |
| `x6_refused_replace_keeps_temp` | a refused replace leaves the finished temporary file it will never publish | 5 |  |
| `x7_remote_publish_replaces` | the remote publishing rename replaces whatever is at the final name (a file nobody decided about) | 0 | `a_cleanup_after_a_lost_publish_answer_keeps_the_file_as_finished` |
| `x8_remote_replace_ignores_decision` | the remote replace does not check that the file at the name is the one the answer was about | 0 | `a_remote_file_that_changed_since_the_answer_is_not_replaced` |
| `x9_local_replace_takes_any_displaced` | the local exchange keeps whatever it displaced (it does not put somebody else's file back; narrow race) | 0 | `localfs::tests::a_file_swapped_in_between_the_look_and_the_swap_is_put_back` |
| `x2_publish_replaces` | publishing a local file replaces whatever is at the final name (the narrow race; the unit tests see it) | 1 | `localfs::tests::publishing_without_a_decision_never_replaces` |
| `x3_no_drain` | the clean-up does not wait for the transfer's in-flight local work (the unit test sees it) | 0 | `partial::tests::cleanup_waits_for_inflight_local_work_and_reports_when_it_could_not` |
| `x5_lost_publish_forgotten` | a publishing rename whose answer was lost is not recognised on the next attempt | 14 |  |
| `n1_cleanup_drops_published` | a clean-up forgets a file that was published (answer lost, then cancelled): the next attempt finds its own copy as a conflict | 0 | `transfer::tests::a_cancel_after_the_local_publish_does_not_lead_to_a_second_copy`; `a_cleanup_after_a_lost_publish_answer_keeps_the_file_as_finished` |
| `n4_local_publish_unrecorded` | a local publish is not recorded before it runs (a cancel that lands during it makes the copy a conflict later; the window is a few microseconds) | 0 | `transfer::tests::a_cancel_after_the_local_publish_does_not_lead_to_a_second_copy` |
| `n5_refusal_keeps_entry` | a refused temporary name leaves an entry for a file that was never created | 0 | `f1_a_new_name_fails_too_and_nothing_is_created`; `f1_fallback_over_an_existing_file_fails_instead_of_truncating_it` |

Numbers are from one run each on the final code (the counts move by a few between runs: the
interleaving with the engine is the scheduler's). A blank last column means the randomised test is
the only catcher. Nothing survives: every mutation is caught by the randomised test or by a named
test.

What the random test cannot see, and what guards it instead:

* `x2`, `x9` (local replace in the window between the look at the target and the swap), `n4` (a
  cancel after the local rename, before the ledger heard of it), `x3` (clean-up that does not wait),
  `x7`, `x8`: windows of microseconds under random scheduling. Each has a unit or regression test that
  makes the window deterministic (a test-only hook in `localfs/unix.rs` and `transfer.rs`, a scripted
  server that changes a file at a chosen request).
* `r1` to `r4`: also guarded by a second, independent check, so the random test cannot tell them apart
  from the correct engine; `r2` removes both of its checks (either one alone is not a bug: the look
  before opening and the identity check on the open handle say the same thing).

Add a mutation here whenever a rule gets a fix: write the test first, make it fail on the mutation,
then fix.
