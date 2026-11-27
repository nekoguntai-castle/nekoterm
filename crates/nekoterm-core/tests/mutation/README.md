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

* publishing never replaces a file nobody decided about: `x2` (local), `x7` (remote), `p1` (the look of the
  no-replace rename), and `x8`/`x9` for replacing only the file the answer was about;
* a server without `posix-rename` refuses to replace an existing file, leaves the original, and
  removes the temporary file it would never publish: `x1`, `x6`;
* `Finished` is honoured only by the name that was written and the stamp the file had: `m2`, `f2`, `f4`;
* a remembered conflict answer is not reused when what it was about changed: `f3`; an "apply to all" answer
  lasts one attempt: `s1`;
* a clean-up waits for in-flight local work: `x3`; a superseded temporary file is swept: `x4`;
  a publish whose answer was lost is recognised: `x5`, `n1`, `n4`, and our file with two names after a failed
  unlink is too: `t1`;
* the user's file under Skip is never replaced: `m6`; `CleanedUp` is announced after the clean-up: `m3`;
* only our own temporary file is continued, or removed: `r1` to `r4`, `n5`, `t2` (a name that holds somebody else's
  file after a failed exchange-back is never reused), `t3` (that failure is reported, not an error);
* review 5: the remote temporary file is created exclusively (`f1_excl_removed`) and a resumed one is a regular file
  that the open handle confirms (`f1_resume_handle_unchecked`, `f1_resume_follows_links`); a link never replaces
  anything (`p3`); a rename never removes the target first or onto itself (`f3_rename_onto_itself_allowed`); the
  session probe finds out that a server's rename replaces (`f5_probe_result_ignored`, `c2` for what an interrupted
  probe leaves); the source is looked at again at the open and after the read (`f6_open_check_removed`,
  `f6_end_check_removed`, `p2` for the local reader's own short-source check); a local publish checks that the
  temporary name is still our file and takes a published link away (`t4`, `t5`); a remote directory that folds case
  is found out (`c1`).
* review 6: a resume starts at the contiguous acknowledged end the ledger recorded, never at the size of the file
  (`r5`, `r7`), and only for a file the ledger records (`r3`); a file at a temporary name that the ledger does not
  record is never removed (`r6`, `r2`); a displaced file that cannot be given back is kept under a name that is not
  one of ours and reported (`d1`, `d2`); the case probe file has the form `find_orphans` lists and is forgotten only
  when it is gone (`q1`, `q2`); a remote temporary name is looked at before the publish (`w1`) and a replace sends
  `posix-rename` directly (`w2`). The random test's server answers some pipelined writes with "connection lost" and
  drops others silently before losing the connection (seeds of an Upload that draw it from their own generator), which
  is what `r5` and `r7` need; the checker accepts an empty probe file only after a connection was lost at a publish
  of that chain.

`UNIT=1` runs the lib unit tests and the regression tests (`sftp_simple`, `sftp_review`, `sftp_review2`,
`sftp_review3`, `sftp_hostile`, `sftp_review5`, `sftp_review5_fixes`). The table is from one run of the whole set at 150 seeds
(from 1), three runs in parallel on copies of the tree. "Unit + regression tests failed" counts failing tests plus the summary
line of each failing test binary, so a single catcher shows as 2 (or 1 when the unit run printed no summary of its own); the named
catchers are the test names (at most four are listed).

| name | breaks | random test, 150 seeds from 1 (failed) | unit + regression tests failed | named catchers (at most four) |
|---|---|---|---|---|
| `m2_no_revalidate` | Finished is honoured with no look at the destination | 21 | 0 + 8 | `finding10_a_partial_of_a_different_source_is_not_continued`; `item4_a_resumed_tree_notices_a_finished_file_that_was_deleted` |
| `m3_early_cleanedup` | CleanedUp is announced before the clean-up is done | 78 | 0 + 2 | `item3_a_new_run_after_a_cancel_is_ordered_after_the_cleanup` |
| `m6_skip_overwrites` | the Skip policy overwrites the user's file | 16 | 0 + 4 | `a_server_without_posix_rename_refuses_to_replace_and_touches_nothing`; `f5_a_server_whose_rename_replaces_never_replaces_a_file_nobody_decided_about` |
| `f2_finished_by_requested_name` | F2: Finished records the requested name, not the one that was written | 45 | 0 + 2 | `f2_rename_tree_resume_does_not_copy_finished_files_again` |
| `f3_decision_not_revalidated` | F3: a remembered conflict answer is reused whatever is at the destination now | 4 | 0 + 5 | `f3_a_remembered_keep_both_name_is_free_or_another_is_chosen`; `f3_an_overwrite_answer_is_not_reused_for_another_file`; `a_remote_file_that_changed_since_the_answer_is_not_replaced` |
| `f4_finished_by_size_only` | F4: Finished is checked by size only (no modification time, no identity) | 9 | 0 + 2 | `f4_a_different_remote_file_of_the_same_size_is_not_finished` |
| `r1_resume_without_tail_check` | our temporary file is continued without comparing its tail with the source | 0 | 0 + 2 | `a_temporary_file_with_a_changed_tail_is_started_again` |
| `r2_resume_without_identity` | a file at our temporary name is continued whatever its identity (a replaced file with the right tail); both the look before and the check on the open handle are removed, either one alone is covered by the other | 0 | 0 + 2 | `a_replaced_temporary_file_with_the_right_tail_is_not_continued` |
| `r3_resume_any_temp` | a remote temporary file is continued even when the ledger has no entry for it (left by an earlier run, or another ledger) | 0 | 0 + 2 | `a_temporary_file_of_another_ledger_is_not_continued` |
| `r4_cleanup_ignores_identity` | the clean-up removes whatever regular file is at our temporary name, not only the file it made | 0 | 2 + 0 | `ssh::sftp::partial::tests::a_file_that_is_not_the_one_we_made_is_not_removed` |
| `x4_superseded_forgotten` | an entry replaced by the entry of another file leaks its temporary file | 46 | 2 + 3 | `ssh::sftp::partial::tests::a_replaced_entry_leaves_its_partial_file_to_the_cleanup`; `a_temp_file_of_an_earlier_source_version_is_not_leaked`; `f3_a_remembered_keep_both_name_is_free_or_another_is_chosen` |
| `x1_replace_by_removing_first` | a server without posix-rename replaces by removing the original first (a lost connection between the steps loses it) | 12 | 0 + 2 | `a_server_without_posix_rename_refuses_to_replace_and_touches_nothing` |
| `x6_refused_replace_keeps_temp` | a refused replace leaves the finished temporary file it will never publish | 5 | 0 + 0 |  |
| `x7_remote_publish_replaces` | the remote publishing rename replaces whatever is at the final name (a file nobody decided about) | 14 | 0 + 10 | `finding11d_names_from_one_server_are_made_safe_for_another`; `finding14_a_failed_fsync_or_setstat_fails_the_transfer`; `finding5_applied_modes_follow_the_umask_and_drop_special_bits` |
| `x8_remote_replace_ignores_decision` | the remote replace does not check that the file at the name is the one the answer was about | 0 | 0 + 2 | `a_remote_file_that_changed_since_the_answer_is_not_replaced` |
| `x9_local_replace_takes_any_displaced` | the local exchange keeps whatever it displaced (it does not put somebody else's file back; narrow race) | 0 | 3 + 0 | `ssh::sftp::localfs::tests::a_file_swapped_in_between_the_look_and_the_swap_is_put_back`; `ssh::sftp::localfs::tests::a_failed_exchange_back_leaves_the_other_file_at_the_temporary_name_and_says_so` |
| `x2_publish_replaces` | publishing a local file replaces whatever is at the final name (the narrow race; the unit tests see it) | 14 | 2 + 0 | `ssh::sftp::localfs::tests::publishing_without_a_decision_never_replaces` |
| `x3_no_drain` | the clean-up does not wait for the transfer's in-flight local work (the unit test sees it) | 0 | 2 + 0 | `ssh::sftp::partial::tests::cleanup_waits_for_inflight_local_work_and_reports_when_it_could_not` |
| `x5_lost_publish_forgotten` | a publishing rename whose answer was lost is not recognised on the next attempt | 12 | 2 + 0 | `ssh::sftp::transfer::tests::a_file_with_two_names_after_a_failed_unlink_is_finished_not_a_conflict` |
| `n1_cleanup_drops_published` | a clean-up forgets a file that was published (answer lost, then cancelled): the next attempt finds its own copy as a conflict | 0 | 2 + 2 | `ssh::sftp::transfer::tests::a_cancel_after_the_local_publish_does_not_lead_to_a_second_copy`; `a_cleanup_after_a_lost_publish_answer_keeps_the_file_as_finished` |
| `n4_local_publish_unrecorded` | a local publish is not recorded before it runs (a cancel that lands during it makes the copy a conflict later; the window is a few microseconds) | 1 | 2 + 0 | `ssh::sftp::transfer::tests::a_cancel_after_the_local_publish_does_not_lead_to_a_second_copy` |
| `n5_refusal_keeps_entry` | a refused temporary name leaves an entry for a file that was never created | 0 | 0 + 3 | `f1_a_new_name_fails_too_and_nothing_is_created`; `f1_fallback_over_an_existing_file_fails_instead_of_truncating_it` |
| `p1_noreplace_rename_no_lstat_guard` | the no-replace rename does not look at the target first (a server whose rename replaces then replaces) | 0 | 0 + 4 | `rename_without_the_posix_extension_says_exists_clearly`; `a_rename_without_overwrite_never_replaces_even_on_a_server_that_would` |
| `p2_local_reader_no_short_check` | the local reader does not notice a source shorter than announced | 0 | 2 + 0 | `ssh::sftp::transfer::tests::the_local_reader_notices_a_source_shorter_than_announced` |
| `p3_copy_link_removes_existing` | a link replaces what is at its name (the old Overwrite behaviour of copy_link) | 0 | 0 + 4 | `r5_2_copy_link_removes_the_users_file_before_the_link_exists`; `f2_a_link_never_replaces_whatever_the_policy` |
| `f1_excl_removed` | F1: the remote temporary file is created without EXCL (a link planted at the name is followed and truncated) | 19 | 0 + 5 | `r5_1_symlink_at_remote_temp_name_is_written_through`; `f1_a_link_swapped_in_between_the_look_and_the_open_is_not_written_through`; `f1_a_link_planted_at_the_partial_file_is_not_continued` |
| `f1_resume_follows_links` | F1: a remote partial file is continued whatever lstat shows and whatever the open handle is (both guards removed; either alone is covered by the other for a link, the open guard alone for a swap between the two) | 1 | 0 + 2 | `f1_a_link_swapped_in_between_the_look_and_the_open_is_not_written_through` |
| `f1_resume_handle_unchecked` | the open handle of a resumed remote partial file is not compared with what lstat saw (a link swapped in between) | 0 | 0 + 1 | `f1_a_link_swapped_in_between_the_look_and_the_open_is_not_written_through` (see the note below) |
| `f3_rename_onto_itself_allowed` | F3: rename with overwrite does not notice that the target is the source | 0 | 0 + 2 | `f3_rename_overwrite_never_removes_first_and_never_onto_itself` |
| `f5_probe_result_ignored` | F5: the probe never concludes that the server's rename replaces | 0 | 0 + 3 | `f5_the_probe_finds_out_what_rename_does_and_cleans_up`; `f5_a_server_whose_rename_replaces_never_replaces_a_file_nobody_decided_about` |
| `f6_end_check_removed` | F6: the source is not looked at again after it was read | 0 | 0 + 4 | `r5_3_a_source_changed_during_the_read_is_published_as_completed`; `f6_a_source_that_changes_during_the_read_is_never_published_mixed` |
| `f6_open_check_removed` | F6: the handle's size and time are not compared with the listing's at the open | 4 | 0 + 2 | `f6_a_source_changed_between_the_listing_and_the_open_is_planned_again` |
| `s1_sticky_kept_across_attempts` | an "apply to all" answer survives pause, requeue and retry | 9 | 0 + 4 | `item6_an_apply_to_all_answer_does_not_survive_a_pause`; `a_sticky_answer_does_not_cover_files_changed_after_it_was_given` |
| `t1_two_names_unrecognised` | our file with two names (a failed unlink after a link) is not recognised as our own published copy | 4 | 2 + 0 | `ssh::sftp::transfer::tests::a_file_with_two_names_after_a_failed_unlink_is_finished_not_a_conflict` |
| `t2_foreign_name_reused` | a temporary name that holds somebody else's file after a failed exchange-back is used (and deleted) again | 0 | 1 + 0 | `ssh::sftp::transfer::tests::a_name_that_holds_somebody_elses_file_is_never_reused_or_removed` (see the note below) |
| `t3_exchange_back_error_propagates` | a failed exchange-back is an error (nobody is told the other file is at the temporary name) | 0 | 2 + 0 | `ssh::sftp::localfs::tests::a_failed_exchange_back_leaves_the_other_file_at_the_temporary_name_and_says_so` |
| `t4_local_publish_no_identity_check` | a local temporary name is published without looking whether it is still our file (and a published link is kept) | 12 | 2 + 0 | `ssh::sftp::transfer::tests::a_link_swapped_in_at_the_temporary_name_is_never_published` |
| `t5_published_link_kept` | a link swapped in between the look and the rename is published and stays | 0 | 2 + 0 | `ssh::sftp::transfer::tests::a_link_swapped_in_at_the_temporary_name_is_never_published` |
| `c1_case_probe_ignored` | a remote directory that folds case is treated as case-sensitive (A and a collide silently) | 0 | 0 + 2 | `a_case_folding_remote_directory_makes_a_and_a_a_reported_collision` |
| `c2_probe_leftovers_never_swept` | probe files left by a lost connection are never removed by a later probe or the end of the transfer | 16 | 0 + 2 | `f5_a_probe_interrupted_by_a_lost_connection_is_cleaned_up_later` |
| `e1_link_at_partial_file_fails_the_resume` | a link that replaces our local partial file between the look and the open that continues it fails the file (ELOOP) instead of starting it again | not in the run of the table (found afterwards by 5,000 fresh seeds, once) | 1 + 0, applied by hand | `ssh::sftp::transfer::tests::a_link_that_replaces_the_partial_file_before_the_resume_opens_it_is_removed` |

Numbers are from one run each on the final code (the counts move by a few between runs: the
interleaving with the engine is the scheduler's). A blank last column means the randomised test is
the only catcher (`x6`: 5 seeds). **Nothing survives** (41 mutations; the table was made before the last engine edits, which are `e1` and the temporary-name hooks, and `e1` was applied by hand): every mutation is caught by the randomised test or by a
named test. Two rows were first seen *surviving* in this run and the test was fixed, then the mutation applied by
hand and seen to fail: `f1_resume_handle_unchecked` (the test's hook swapped the link at the tail check's read, so the
`lstat` guard caught it first; it now swaps at the open that continues the file and the user's file is longer than ours,
which is what the size comparison of the handle sees) and `t2_foreign_name_reused` (the test described a source whose
time was not the file's, so the copy was planned again under another temporary name and never touched the foreign name).

What the random test cannot see, and what guards it instead:

* `x2`, `x9` (local replace in the window between the look at the target and the swap), `n4` (a
  cancel after the local rename, before the ledger heard of it), `x3` (clean-up that does not wait),
  `x7`, `x8`, `t4`, `t5`: windows of microseconds under random scheduling. Each has a unit or regression test that
  makes the window deterministic (a test-only hook in `localfs/unix.rs` and `transfer.rs`, a scripted
  server that changes a file at a chosen request).
* `r1` to `r4`: also guarded by a second, independent check, so the random test cannot tell them apart
  from the correct engine; `r2` removes both of its checks (either one alone is not a bug: the look
  before opening and the identity check on the open handle say the same thing); `f1_resume_follows_links` and `t4` likewise
  remove both of two guards (a link at the temporary name is refused by the look and by the handle comparison;
  a swapped temporary name by the look before the rename and the removal of the link after it).
* `p2` (the local reader's short-source check): after the source handle check at the open and the one after the read, the
  public paths never reach it; only a direct call of the pump does (`the_local_reader_notices_a_source_shorter_than_announced`).
* what the random test now does that it did not: the user acts *while a pass runs* (creates the name being copied, plants a link at a
  visible temporary name that points at a sentinel file outside the destination, which must stay as it was; the destination must hold
  no link the test did not plant), a server whose plain rename replaces (with and without `hardlink@openssh.com`), sources rewritten
  while they are copied (every destination file is one complete version), and an "Overwrite all" excuses only what the user did before
  the answer and within the attempt it was given in.

**Review 6.** Measured on the tree of the sixth-review fixes: 150 seeds from 1 with the lib unit tests and the regression tests
(`UNIT=1`), except `r5` and `r7`, which were run on 400 seeds from 1 without the other tests after the random test's write faults
were made denser (see below). The 150-seed runs of the other rows used the checker before its last relaxation, so a count of 1 in a
row that none of the other tests caught (`t2`, `d2`, `q2` before the tests below were added) is that checker's noise on seeds with
write faults, not a catch. `r2`, `r3`, `r6`, `e1`, `t2` and `t3` replace the older rows of the same names above (their text moved).

| name | breaks | random test | unit + regression tests failed | named catchers |
|---|---|---|---|---|
| `r2_resume_without_identity` | a file at our temporary name is continued whatever its identity (both guards removed) | 1 of 150 (noise) | 0 + 2 | `a_replaced_temporary_file_with_the_right_tail_is_not_continued` |
| `r3_resume_any_temp` | a temporary file is continued although the ledger has no entry for it | 0 of 150 | 2 + 4 | `a_file_at_our_temporary_name_that_the_ledger_does_not_record_is_never_removed`; `r6_a_new_ledger_does_not_continue_or_remove_a_leftover` |
| `r5_resume_at_the_file_size` | a resume starts at the size of the temporary file, not at the acknowledged end (a hole is published) | **15 of 400** | 0 + 3 | `r6_resume_after_a_failed_write_publishes_a_hole`; `r6_resume_after_lost_connection_publishes_a_hole`; `a_resume_starts_at_the_acknowledged_end_not_at_the_size_of_the_file` |
| `r6_unrecorded_file_removed` | a file at a temporary name that the ledger does not record is taken for ours and removed | 0 of 150 | 2 + 2 | `a_file_at_our_temporary_name_that_the_ledger_does_not_record_is_never_removed`; `r6_a_file_at_our_remote_temporary_name_is_not_removed` |
| `r7_acked_not_recorded` | the acknowledged end is not recorded after a pump (a resume starts at the size) | **18 of 400** | 3 + 4 | `pause_keeps_partial_and_resume_finishes`; `r6_resume_after_a_failed_write_publishes_a_hole` |
| `t2_foreign_name_reused` | a name marked as holding somebody else's file is used again | 1 of 150 (noise) | 0 + 0 | none: the ownership look (`r6`) keeps such a file from being removed or written through by itself, so the mark is a second guard, not a separate rule |
| `t3_exchange_back_error_propagates` | a failed exchange-back is an error | 0 of 150 | 3 + 0 | `a_displaced_file_that_cannot_be_given_back_is_kept_under_a_name_that_says_so`; `a_failed_exchange_back_leaves_the_other_file_at_the_temporary_name_and_says_so` |
| `d1_displaced_left_at_the_temporary_name` | a displaced file that cannot be given back stays at our temporary name | 1 of 150 (noise) | 2 + 0 | `a_displaced_file_that_cannot_be_given_back_is_kept_under_a_name_that_says_so`; `a_user_file_that_a_failed_give_back_displaced_is_kept_and_reported` |
| `d2_displaced_not_reported` | the user is not told where the displaced file is | 1 of 150 (noise) | 1 (added after the run) | `a_user_file_that_a_failed_give_back_displaced_is_kept_and_reported` (seen failing with the mutation) |
| `e1_link_at_partial_file_fails_the_resume` | a link at the partial file's name fails the file instead of starting it again under another name | 0 of 150 | 2 + 0 | `a_link_that_replaces_the_partial_file_before_the_resume_opens_it_is_left_alone` |
| `q1_case_probe_old_name` | the case probe file has a name `find_orphans` does not list | 1 of 150 (noise) | 0 + 2 | `a_case_folding_remote_directory_makes_a_and_a_a_reported_collision` (it names the probe); `r6_case_probe_left_in_no_delete_dir_is_not_listed` fails on the old code |
| `q2_case_probe_forgotten_on_any_error` | a case probe file whose removal was refused is forgotten | 0 of 150 | 1 (added after the run) | `r6_a_case_probe_whose_removal_was_refused_once_is_removed_later` (seen failing with the mutation) |
| `w1_no_look_at_the_remote_temporary_name` | a remote temporary name is published without the look at it | 1 of 150 (noise) | 0 + 2 | `r6_a_link_swapped_in_at_the_remote_temporary_name_is_not_published` |
| `w2_replace_goes_through_rename` | a replace makes the three extra requests of the general rename | 1 of 150 (noise) | 0 + 2 | `r6_a_replace_sends_posix_rename_without_further_lookups` |

The random test's server now fails some pipelined writes (every third write after the first of a file, on the seeds that draw
write faults: 35 % of the Upload seeds, from a generator of their own): half are answered with a failure (that file fails for good and
keeps its partial file, with the writes behind it done), half are dropped silently and the connection is lost a moment later. Those
seeds may end `Failed`, or keep a partial file, and need not copy every file; every published file is still checked against its source.
The unmodified tree on 2,000 fresh seeds (50001, 50501, 51001, 51501, 500 each) failed one, seed 50374: a checker bug (the user rewrote, while a pass ran, the very name the engine had given its "keep both" copy, after the engine had looked at it), fixed in the checker (`copy_rewritten_live`, with its own unit test); it failed the same way on the tree before the sixth-review fixes.

**Review 7.** 100 seeds from 70001 with the lib unit tests and the regression tests (`UNIT=1`), except `r5` and `r7`
(400 seeds from 70001, random test only, after the write faults were capped at two per temporary file: with more, a file of
many chunks failed again at every attempt and a chain never ended, which looked like a hang on seed 71573 and was the test's own livelock).

| name | breaks | random test | unit + regression tests failed | named catchers |
|---|---|---|---|---|
| `s1_refusal_keeps_the_entry` | the look at the remote temporary name refuses, and the ledger still records the name as ours (a retry or a clean-up removes the file) | 0 of 100 | 0 + 2 | `r7_a_file_swapped_in_at_the_remote_temp_survives_every_retry` |
| `s2_extended_temp_continued_and_published` | a remote temporary file longer than the source is continued and published with the trailing bytes (both guards removed) | 0 of 100 | 0 + 2 | `r7_a_temporary_file_extended_by_a_third_party_is_never_published_with_junk` |
| `s3_target_look_before_temp_look` | the look at the temporary name sits between the look at the target and the rename | 0 of 100 | 0 + 2 | `r7_the_look_at_the_temporary_name_comes_before_the_look_at_the_target` |
| `s4_local_no_identity_is_ours` | a local file with no recorded identity is taken for ours by the clean-up | 0 of 100 | 1 (added after the run) | `a_local_entry_without_a_recorded_identity_removes_nothing` (seen failing with the mutation); the name loop of a transfer has a second guard in the writer's `fresh`, so the transfer test alone does not see it |
| `s5_begin_temp_forgets_identity` | the entry made again before the open forgets the identity of its file | 0 of 100 | 1 (added after the run) | `an_entry_made_again_for_the_same_name_keeps_the_identity_of_its_file` (seen failing with the mutation); with `s4` intact the transfer-level test is covered by the other guard |
| `s6_displaced_name_cut_mid_character` | the name of a displaced file is cut inside a character | 0 of 100 | 2 + 0 | `the_displaced_name_of_a_long_multi_byte_name_is_still_text_and_fits` |
| `s7_temp_mtime_compared` | the modification time of the temporary file is compared with the one before the close | 0 of 100 | 0 + 3 | `r7_a_changed_modification_time_of_the_temporary_file_does_not_stop_the_publish` |
| `s8_publishing_kept_on_refusal` | the record of a publish in progress stays after a refusal that did not publish | 0 of 100 | 0 + 0 | **none**: the record is not visible outside the crate and no test reaches it; the change is unverified |
| `r5_resume_at_the_file_size` | (as above, review 6) | 1 of 400 | 0 + 3 | the hole tests |
| `r7_acked_not_recorded` | (as above, review 6) | 1 of 400 | 3 + 4 | see above |
| `r2_resume_without_identity`, `r3_resume_any_temp`, `r6_unrecorded_file_removed`, `n5_refusal_keeps_entry`, `w1_no_look_at_the_remote_temporary_name`, `x7_remote_publish_replaces`, `x8_remote_replace_ignores_decision` | (their text moved: updated) | 0 to 8 of 100 | caught (2 to 10) | the named tests of their rows |

The random test's write faults are capped at two for each temporary file. With that cap the random test sees the two hole mutants rarely (1 of 400 seeds each); the integration tests and unit tests above are what catch them. The checker keeps a partial file only for a file that failed with the injected
write error, at most one for each such failure; "no temporary left after `CleanedUp`" applies to every temporary file that no fault hit; a
transfer that ends `Failed` on a write-fault seed must carry the injected error.

**Review 8.** 100 seeds from 90001 with the lib unit tests and the regression tests (`UNIT=1`). The mutations whose text moved with the
restructured name loop (`r1`, `r2`, `r5`, `s1`, `s2`, `f1_resume_follows_links`) were updated and rerun.

| name | breaks | random test | unit + regression tests failed | named catchers |
|---|---|---|---|---|
| `u1_no_disown_no_bound_no_guard` | a file at a recorded name that is not what we wrote is not disowned, the size bound is off and the removal paths ignore the not-ours list (all three: each alone is covered by the others) | 0 of 100 | 2 + 7 | `no_removal_path_touches_a_name_marked_not_ours`; `r6_a_file_at_our_remote_temporary_name_is_not_removed` and the review 8 tests |
| `u3_removal_ignores_not_ours` | the removal paths no longer refuse a name marked not ours (an entry or a superseded one still records it) | 0 of 100 | 2 + 0 | `no_removal_path_touches_a_name_marked_not_ours` (the other guards keep the transfer-level tests passing) |
| `u5_finish_compares_the_stat_size` | the temporary file is compared with the source's stat size, not with what was written | 0 of 100 | 0 + 2 | `r8_a_source_that_reports_size_zero_but_has_content_is_published` |
| `s1_refusal_keeps_the_entry` | the refusal before a publish no longer disowns the name | 0 of 100 | **0** | **none**: the next attempt's tail check disowns a swapped file of another content, so the swap is still never removed; the guard is a second layer |
| `s2_extended_temp_continued_and_published` | (updated text) | 0 of 100 | 0 + 2 | `r7_a_temporary_file_extended_by_a_third_party_is_never_published_with_junk` |
| `s4`, `s5`, `r1`, `r2`, `r3`, `r5`, `r6`, `n5` | (as before) | 0 to 6 of 100 | caught | the named tests of their rows |
| `f1_resume_follows_links` | the open-time guards of a remote resume are removed | 0 of 100 | **0** | **none**: the name loop's check that the name is a regular file (`owned`) comes first now; the open-time guards are a second layer |

What the random test does now: a partial file of a failed file may stay on a write-fault seed only for a temporary file that an
injected fault hit, at most one for each failure of that file with the injected error; "no temporary left after `CleanedUp`" applies to
every temporary file that no fault hit; and a rewritten keep-both copy excuses a missing copy only at the name the engine reported.

Add a mutation here whenever a rule gets a fix: write the test first, make it fail on the mutation,
then fix.
