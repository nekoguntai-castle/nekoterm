#!/usr/bin/env python3
"""Apply or restore one mutation of the SFTP engine (see README.md).

    mutate.py list
    mutate.py apply NAME      # backs the touched file up, edits it
    mutate.py restore         # puts every backed-up file back

Each mutation replaces one exact piece of source text (it must occur exactly once), so a
refactoring that moves the text makes the mutation fail loudly instead of silently testing
nothing. The original file is kept in `$MUTATION_BACKUP` (default: next to this script, in
`.backup/`) and `restore` is safe to run twice. Never run it on a tree with edits you have not
committed or saved elsewhere unless you let `run.sh` restore: it restores from its own backup,
not from git.
"""
import os
import pathlib
import shutil
import sys

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent  # crates/nekoterm-core
SRC = ROOT / "src" / "ssh" / "sftp"
BACKUP = pathlib.Path(os.environ.get("MUTATION_BACKUP", HERE / ".backup"))

# name: (file, exact old text, new text, what it breaks)
M = {
    # ---- ledger and conflicts ---------------------------------------------------------------
    "m2_no_revalidate": (
        "transfer.rs",
        "            if now.as_ref().is_some_and(|i| stamp.matches(i)) {",
        "            if now.is_some() || true {",
        "Finished is honoured with no look at the destination",
    ),
    "m3_early_cleanedup": (
        "queue.rs",
        "            let deadline = Instant::now() + Duration::from_secs(10);",
        "            q.end_cleanup(id);\n            let deadline = Instant::now() + Duration::from_secs(10);",
        "CleanedUp is announced before the clean-up is done",
    ),
    "m6_skip_overwrites": (
        "transfer.rs",
        "ConflictPolicy::Skip => return Ok(ConflictAction::Skip),",
        "ConflictPolicy::Skip => return Ok(ConflictAction::Overwrite),",
        "the Skip policy overwrites the user's file",
    ),
    "f2_finished_by_requested_name": (
        "transfer.rs",
        "                .finish(dst, &ident_req, final_dst.name_bytes(), stamp);",
        "                .finish(dst, &ident_req, dst.name_bytes(), stamp);",
        "F2: Finished records the requested name, not the one that was written",
    ),
    "f3_decision_not_revalidated": (
        "transfer.rs",
        "            let about_ok = stamp_matches(&d.about, at_dst.as_ref());\n            let name_ok = match (&d.action, &d.chosen) {\n                (ConflictAction::Rename, Some(n)) => dst.sibling(n).lstat().await?.is_none(),\n                _ => true,\n            };",
        "            let about_ok = true;\n            let name_ok = true;",
        "F3: a remembered conflict answer is reused whatever is at the destination now",
    ),
    "f4_finished_by_size_only": (
        "transfer.rs",
        "            if now.as_ref().is_some_and(|i| stamp.matches(i)) {",
        "            if now.as_ref().is_some_and(|i| stamp.size == i.size && stamp.kind == i.kind) {",
        "F4: Finished is checked by size only (no modification time, no identity)",
    ),
    # ---- our own temporary file: resume and clean-up -------------------------------------
    "r1_resume_without_tail_check": (
        "transfer.rs",
        "                        if tail_matches(src, &cand, have, o.resume_check_bytes).await? {",
        "                        if true {",
        "our temporary file is continued without comparing its tail with the source",
    ),
    "r2_resume_without_identity": (
        "transfer.rs",
        [
            ("                    if owned(&cand, id, &i)\n", "                    if true\n"),
            ("                        Ok(f)\n                            if expect_id\n                                .is_some_and(|e| localfs::file_id(&f).is_some_and(|i| i != e))\n                                || !localfs::is_plain_own_file(&f) =>\n", "                        Ok(f) if false =>\n"),
        ],
        None,
        "a file at our temporary name is continued whatever its identity (a replaced file with the right tail); both the look before and the check on the open handle are removed, either one alone is covered by the other",
    ),
    "r3_resume_any_temp": (
        "transfer.rs",
        [
            ("        _ => None,\n    };\n    // The name of the temporary file.", "        _ => Some((temp_name(&final_dst.name_bytes(), &ident, 0), None, u64::MAX)),\n    };\n    // The name of the temporary file."),
            ("            Some(i) => match run.temps.owns_temp(&cand) {", "            Some(i) => match run.temps.owns_temp(&cand).or(Some(None)) {"),
        ],
        None,
        "a temporary file is continued even when the ledger has no entry for it (left by an earlier run, or another ledger)",
    ),
    "r5_resume_at_the_file_size": (
        "transfer.rs",
        "                        && let Some(have) = i.size.map(|h| h.min(*acked)).filter(|h| *h > 0 && *h <= total)",
        "                        && let Some(have) = i.size.map(|h| h.max(*acked * 0)).filter(|h| *h > 0 && *h <= total)",
        "review 6: a resume starts at the size of the temporary file, not at the end of what was acknowledged (pipelined writes leave holes above it)",
    ),
    "r6_unrecorded_file_removed": (
        "transfer.rs",
        "            Some(i) => match run.temps.owns_temp(&cand) {",
        "            Some(i) => match run.temps.owns_temp(&cand).or(Some(None)) {",
        "review 6: a file at a temporary name that the ledger does not record is taken for ours and removed",
    ),
    "r7_acked_not_recorded": (
        "transfer.rs",
        "    run.temps.set_acked(dst, bytes_written);",
        "    let _ = bytes_written;",
        "review 6: the contiguous acknowledged end is not recorded after a pump (a resume then starts at the size of the file)",
    ),
    "r4_cleanup_ignores_identity": (
        "partial.rs",
        "    info.kind == FileType::File && (id.is_none() || info.id.is_none() || id == info.id)",
        "    let _ = id;\n    info.kind == FileType::File",
        "the clean-up removes whatever regular file is at our temporary name, not only the file it made",
    ),
    "x4_superseded_forgotten": (
        "partial.rs",
        "            Some(s @ FileState::Temp { .. }) => {\n                g.superseded.push(s);\n                self.dirty.store(true, Ordering::Relaxed);\n            }\n            _ => {}\n        }\n        g.files.insert(",
        "            Some(_) => {}\n            _ => {}\n        }\n        g.files.insert(",
        "an entry replaced by the entry of another file leaks its temporary file",
    ),
    # ---- publishing and the lost answer ----------------------------------------------------
    "x1_replace_by_removing_first": (
        "transfer.rs",
        [
            ("        && !c.extensions().posix_rename\n    {\n        // (A finished temporary file", "        && false\n    {\n        // (A finished temporary file"),
            ("    Err(SftpError::ReplaceUnavailable {\n        path: Dest::Remote(c.clone(), fp.clone()).display(),\n    })\n}", "    c.remove_file(fp.clone()).await?;\n    c.rename(tp.clone(), fp.clone(), false).await?;\n    Ok(true)\n}"),
        ],
        None,
        "a server without posix-rename replaces by removing the original first (a lost connection between the steps loses it)",
    ),
    "x6_refused_replace_keeps_temp": (
        "transfer.rs",
        "        let _ = run.temps.remove_partial_of(dst).await;\n        return Err(SftpError::ReplaceUnavailable {",
        "        return Err(SftpError::ReplaceUnavailable {",
        "a refused replace leaves the finished temporary file it will never publish",
    ),
    "x7_remote_publish_replaces": (
        "transfer.rs",
        "    match c.rename(tp.clone(), fp.clone(), false).await {\n        Ok(()) => Ok(Pub::Done),\n        Err(SftpError::Exists { .. }) => Ok(Pub::Exists),",
        "    match c.rename(tp.clone(), fp.clone(), true).await {\n        Ok(()) => Ok(Pub::Done),\n        Err(SftpError::Exists { .. }) => Ok(Pub::Exists),",
        "the remote publishing rename replaces whatever is at the final name (a file nobody decided about)",
    ),
    "x8_remote_replace_ignores_decision": (
        "transfer.rs",
        "        Some(i) if !st.matches(&i) || i.kind != FileType::File => return Ok(Pub::Exists),",
        "        Some(i) if i.kind != FileType::File => return Ok(Pub::Exists),",
        "the remote replace does not check that the file at the name is the one the answer was about",
    ),
    "x9_local_replace_takes_any_displaced": (
        "localfs/unix.rs",
        "                if displaced.is_some_and(|d| d.same_file(expect)) {",
        "                if displaced.is_some() || true {",
        "the local exchange keeps whatever it displaced (it does not put somebody else's file back; narrow race)",
    ),
    "x2_publish_replaces": (
        "localfs/unix.rs",
        "    fn rename_noreplace(&self, a: &CString, b: &CString) -> io::Result<bool> {\n        let fd = self.fd.as_raw_fd();",
        "    fn rename_noreplace(&self, a: &CString, b: &CString) -> io::Result<bool> {\n        let fd = self.fd.as_raw_fd();\n        return cvt_retry(|| unsafe { libc::renameat(fd, a.as_ptr(), fd, b.as_ptr()) }).map(|_| true);",
        "publishing a local file replaces whatever is at the final name (the narrow race; the unit tests see it)",
    ),
    "x3_no_drain": (
        "partial.rs",
        "        let drained = self\n            .inflight\n            .drained(bound.min(Duration::from_secs(5)))\n            .await;",
        "        let drained = true;",
        "the clean-up does not wait for the transfer's in-flight local work (the unit test sees it)",
    ),
    "x5_lost_publish_forgotten": (
        "transfer.rs",
        "        if now.as_ref().is_some_and(|i| st.matches(i)) && (tinfo.is_none() || two_names) {",
        "        if false && now.as_ref().is_some_and(|i| st.matches(i)) && (tinfo.is_none() || two_names) {",
        "a publishing rename whose answer was lost is not recognised on the next attempt",
    ),
    "n1_cleanup_drops_published": (
        "partial.rs",
        "                    me.adopt(&k, done);",
        "                    let _ = done;",
        "a clean-up forgets a file that was published (answer lost, then cancelled): the next attempt finds its own copy as a conflict",
    ),
    "n4_local_publish_unrecorded": (
        "transfer.rs",
        "                if let Some(m) = &seen {\n                    temps.set_publishing(\n                        &key,\n                        Some(Stamp {\n                            kind: FileType::File,\n                            size: Some(m.size),\n                            mtime: m.mtime,\n                            id: m.id,\n                            nanos: m.nanos,\n                        }),\n                    );\n                }",
        "                let _ = (&temps, &key, &seen);",
        "a local publish is not recorded before it runs (a cancel that lands during it makes the copy a conflict later; the window is a few microseconds)",
    ),
    "n5_refusal_keeps_entry": (
        "transfer.rs",
        "            if start == 0 {\n                run.temps.discard(dst);\n            }\n            return Err(SftpError::AtomicUnavailable {",
        "            return Err(SftpError::AtomicUnavailable {",
        "a refused temporary name leaves an entry for a file that was never created",
    ),
    # ---- review 5: the reviewer's predicted survivors ------------------------------------------------
    "p1_noreplace_rename_no_lstat_guard": (
        "client.rs",
        "        if !plain_only && self.try_lstat(&to).await?.is_some() {\n            return Err(SftpError::Exists { path: to.display() });\n        }\n",
        "",
        "the no-replace rename does not look at the target first (a server whose rename replaces then replaces)",
    ),
    "p2_local_reader_no_short_check": (
        "pump.rs",
        "            if let Some(total) = size\n                && off < total\n            {\n                return Err(SftpError::SizeMismatch {\n                    path: Untrusted::line(\"source\", 10),",
        "            if let Some(total) = size\n                && off < total\n                && false\n            {\n                return Err(SftpError::SizeMismatch {\n                    path: Untrusted::line(\"source\", 10),",
        "the local reader does not notice a source shorter than announced",
    ),
    "p3_copy_link_removes_existing": (
        "tree.rs",
        "        Ok(Some(_)) => {\n            ctx.walk_skip();\n            ctx.rep()\n                .warn(format!(\"link {shown} not created: the name is taken\"));\n            ctx.run.emit(FileEvent::Skipped {\n                path: shown.clone(),\n                reason: SkipReason::LinkNameTaken,\n            });\n            return Ok(());\n        }",
        "        Ok(Some(_)) => {\n            let _ = dst.remove_file().await;\n        }",
        "a link replaces what is at its name (the old Overwrite behaviour of copy_link)",
    ),
    # ---- review 5: one per fix --------------------------------------------------------------------------
    "f1_excl_removed": (
        "transfer.rs",
        "        .or(OpenFlags::EXCLUSIVE);\n    for _ in 0..4 {",
        "        .or(OpenFlags::TRUNCATE);\n    for _ in 0..4 {",
        "F1: the remote temporary file is created without EXCL (a link planted at the name is followed and truncated)",
    ),
    "f1_resume_follows_links": (
        "transfer.rs",
        [
            ("                if a.file_type() != FileType::File {\n                    return Err(SftpError::Conflict { path: p.display() });\n                }\n", ""),
            ("                        let same = matches!(h.file_type(), FileType::File | FileType::Unknown)\n", "                        let same = true\n                            || matches!(h.file_type(), FileType::File | FileType::Unknown)\n"),
        ],
        None,
        "F1: a remote partial file is continued whatever lstat shows and whatever the open handle is (both guards removed; either alone is covered by the other for a link, the open guard alone for a swap between the two)",
    ),
    "f1_resume_handle_unchecked": (
        "transfer.rs",
        "                        let same = matches!(h.file_type(), FileType::File | FileType::Unknown)\n",
        "                        let same = true\n                            || matches!(h.file_type(), FileType::File | FileType::Unknown)\n",
        "F1: the open handle of a resumed remote partial file is not compared with what lstat saw (a link swapped in between)",
    ),
    "f3_rename_onto_itself_allowed": (
        "client.rs",
        "                if rf == rt {",
        "                if false && rf == rt {",
        "F3: rename with overwrite does not notice that the target is the source",
    ),
    "f5_probe_result_ignored": (
        "transfer.rs",
        "        c.set_rename_replaces(r);",
        "        c.set_rename_replaces(false && r);",
        "F5: the probe never concludes that the server's rename replaces",
    ),
    "f6_end_check_removed": (
        "transfer.rs",
        "        Ok(PumpEnd::Done) => match source_changed(&reader, &at_open).await {",
        "        Ok(PumpEnd::Done) => match Ok::<Option<Info>, SftpError>(None) {",
        "F6: the source is not looked at again after it was read",
    ),
    "f6_open_check_removed": (
        "transfer.rs",
        "    if let Some(h) = &at_open\n        && source_moved(src_info, h)\n    {",
        "    if let Some(h) = &at_open\n        && source_moved(src_info, h)\n        && false\n    {",
        "F6: the handle's size and time are not compared with the listing's at the open",
    ),
    "s1_sticky_kept_across_attempts": (
        "engine.rs",
        "    run.temps.clear_sticky();",
        "",
        "an \"apply to all\" answer survives pause, requeue and retry",
    ),
    "t1_two_names_unrecognised": (
        "transfer.rs",
        "        if now.as_ref().is_some_and(|i| st.matches(i)) && (tinfo.is_none() || two_names) {",
        "        if now.as_ref().is_some_and(|i| st.matches(i)) && tinfo.is_none() {",
        "our file with two names (a failed unlink after a link) is not recognised as our own published copy",
    ),
    "t2_foreign_name_reused": (
        "transfer.rs",
        "        if run.temps.is_not_ours(&cand) {",
        "        if false && run.temps.is_not_ours(&cand) {",
        "a temporary name that holds somebody else's file after a failed exchange-back is used again (the ledger's ownership look alone may still keep it from being removed: see the table)",
    ),
    "t3_exchange_back_error_propagates": (
        "localfs/unix.rs",
        "                    Err(_) => {\n                        // Not left at a name that looks like ours",
        "                    Err(e) => return Err(e),\n                    #[allow(unreachable_patterns)]\n                    Err(_) => {\n                        // Not left at a name that looks like ours",
        "a failed exchange-back is an error (nobody is told the other file is at the temporary name)",
    ),
    "d1_displaced_left_at_the_temporary_name": (
        "localfs/unix.rs",
        "                        Publish::NotRestored(moved.then_some(kept))",
        "                        let _ = (moved, kept);\n                        Publish::NotRestored(None)",
        "review 6: a displaced file that cannot be given back stays at our temporary name (a later start deletes it, find_orphans offers it)",
    ),
    "d2_displaced_not_reported": (
        "transfer.rs",
        "                run.temps.note_displaced(final_dst.display(), at.display());",
        "                let _ = at;",
        "review 6: the user is not told where the displaced file is",
    ),
    "t4_local_publish_no_identity_check": (
        "transfer.rs",
        [
            ("                    if !still {\n                        return Ok((seen, localfs::Publish::Exists(None)));\n                    }", "                    let _ = still;"),
            ("                    && n.kind == localfs::Kind::Symlink\n", "                    && n.kind == localfs::Kind::Symlink\n                    && false\n"),
        ],
        None,
        "a local temporary name is published without looking whether it is still our file (and a published link is kept)",
    ),
    "t5_published_link_kept": (
        "transfer.rs",
        "                    && n.kind == localfs::Kind::Symlink\n",
        "                    && n.kind == localfs::Kind::Symlink\n                    && false\n",
        "a link swapped in between the look and the rename is published and stays",
    ),
    "c1_case_probe_ignored": (
        "tree.rs",
        "            && super::transfer::remote_folds_case(&run.temps, c, p).await == Some(true)",
        "            && false\n            && super::transfer::remote_folds_case(&run.temps, c, p).await == Some(true)",
        "a remote directory that folds case is treated as case-sensitive (A and a collide silently)",
    ),
    "e1_link_at_partial_file_fails_the_resume": (
        "transfer.rs",
        "                        Err(e) if localfs::refused_a_link(&e) => {\n                            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));\n                        }\n",
        "",
        "a link that replaces our local partial file between the look and the open that continues it fails the file (ELOOP) instead of starting it again under another name",
    ),
    # ---- review 6 --------------------------------------------------------------------------------------
    "q1_case_probe_old_name": (
        "transfer.rs",
        "    let name = String::from_utf8(probe_name()).ok()?;",
        "    let name = String::from_utf8(probe_name())\n        .ok()?\n        .replace(\".probe.\", \".nekocase-\");",
        "review 6: the case probe file has a name that find_orphans does not list",
    ),
    "q2_case_probe_forgotten_on_any_error": (
        "transfer.rs",
        "    if match c.remove_file(&lower).await {\n        Ok(()) => true,\n        Err(e) => e.is_no_such_file(),\n    } {",
        "    if matches!(\n        c.remove_file(&lower).await,\n        Ok(()) | Err(SftpError::Status { .. })\n    ) {",
        "review 6: a case probe file whose removal was refused is forgotten (nothing removes it later, nothing says it is there)",
    ),
    "w1_no_look_at_the_remote_temporary_name": (
        "transfer.rs",
        [
            ("    if c.extensions().posix_rename && !temp_is_what_we_wrote(c, tp, written).await? {\n        return Ok(Pub::TempChanged);\n    }\n    match c.try_lstat(fp)", "    match c.try_lstat(fp)"),
            ("    if !temp_is_what_we_wrote(c, tp, written).await? {\n        return Ok(Pub::TempChanged);\n    }\n    if c.rename_replaces()", "    if c.rename_replaces()"),
        ],
        None,
        "review 6: the remote temporary name is published without looking whether it is still what the handle said (a link swapped in)",
    ),
    "w2_replace_goes_through_rename": (
        "transfer.rs",
        "        c.posix_rename_direct(tp, fp).await?;",
        "        c.rename(tp.clone(), fp.clone(), true).await?;",
        "review 6: a replace makes the three extra requests of the general rename (lstat of the target, realpath twice)",
    ),
    "c2_probe_leftovers_never_swept": (
        "transfer.rs",
        "    for d in temps.take_probes() {\n        match &d {",
        "    for d in Vec::<Dest>::new() {\n        match &d {",
        "probe files left by a lost connection are never removed by a later probe or the end of the transfer",
    ),
    # ---- review 7 -------------------------------------------------------------------------------------------
    "s1_refusal_keeps_the_entry": (
        "transfer.rs",
        "                run.temps.set_publishing(p.dst, None);\n                run.temps.disown_temp(p.dst, target);",
        "                run.temps.set_publishing(p.dst, None);\n                let _ = target;",
        "review 7: when the look at the remote temporary name refuses, the ledger still records the name as ours (a retry or a clean-up removes the file that was swapped in)",
    ),
    "s2_extended_temp_continued_and_published": (
        "transfer.rs",
        [
            ("                        && !matches!((i.size, size), (Some(have), Some(total)) if have > total) =>\n", "                        =>\n"),
            ("            if matches!(stamp.size, Some(have) if have != p.wrote) {", "            if false && matches!(stamp.size, Some(have) if have != p.wrote) {"),
        ],
        None,
        "review 7: a remote temporary file longer than the source is continued and published with the trailing bytes (both guards removed: the resume refusal and the size check before the publish; either alone covers the other for an extension between two attempts)",
    ),
    "s3_target_look_before_temp_look": (
        "transfer.rs",
        [
            ("    if c.extensions().posix_rename && !temp_is_what_we_wrote(c, tp, written).await? {\n        return Ok(Pub::TempChanged);\n    }\n    match c.try_lstat(fp)", "    match c.try_lstat(fp)"),
            ("        // (Straight to `posix-rename`: the look at the target above is the engine's own, and the source is\n        // our temporary name, never the target.)\n", "        if !temp_is_what_we_wrote(c, tp, written).await? {\n            return Ok(Pub::TempChanged);\n        }\n"),
        ],
        None,
        "review 7: the look at the temporary name sits between the look at the target and the rename",
    ),
    "s4_local_no_identity_is_ours": (
        "partial.rs",
        "                    (None, Some(_)) => false,\n                    // (A platform that gives no identity at all.)",
        "                    (None, Some(_)) => true,\n                    // (A platform that gives no identity at all.)",
        "review 7: a local file with no recorded identity is taken for ours (the clean-up and the loop of names)",
    ),
    "s5_begin_temp_forgets_identity": (
        "partial.rs",
        "                publishing = p;\n                id = old_id;",
        "                publishing = p;\n                let _ = old_id;",
        "review 7: the ledger forgets the identity of the file when the entry is made again before the open (with s4 the second half of the same hole)",
    ),
    "s6_displaced_name_cut_mid_character": (
        "localfs/unix.rs",
        "    while keep > 0 && keep < name.len() && (name[keep] & 0xC0) == 0x80 {\n        keep -= 1;\n    }",
        "",
        "review 7: the name of a displaced file is cut inside a character",
    ),
    "s7_temp_mtime_compared": (
        "transfer.rs",
        "            i.kind == FileType::File && !differs(i.size, written.size)\n",
        "            i.kind == FileType::File && !differs(i.size, written.size) && !differs(i.mtime, written.mtime)\n",
        "review 7: the modification time of the temporary file is compared with the one before the close (a server that sets it when the handle closes refuses every publish)",
    ),
    "s8_publishing_kept_on_refusal": (
        "transfer.rs",
        "                        if !(e.lost_session() || e.is_transient()) {\n                            run.temps.set_publishing(p.dst, None);\n                        }",
        "",
        "review 7: the record of a publish in progress stays after a refusal that did not publish (no test: the record is not visible outside the crate)",
    ),
    # ---- review 8 -------------------------------------------------------------------------------------------
    "u1_no_disown_no_bound_no_guard": (
        "partial.rs",
        [
            ("        Dest::Remote(..) => size_within(bound, info.size),", "        Dest::Remote(..) => true,"),
            ("            .chain(g.not_ours.iter().cloned())\n            .collect()", "            .collect()"),
            ("        g.not_ours.insert(n.clone());\n        let k = key_of(dst);", "        let k = key_of(dst);\n        let _ = &n;\n        return;"),
        ],
        None,
        "review 8: a file at a recorded name that is not what we wrote is neither disowned nor protected by the size bound nor by the not-ours list (all three guards removed; each alone is covered by the others)",
    ),
    "u3_removal_ignores_not_ours": (
        "partial.rs",
        "            .chain(g.not_ours.iter().cloned())\n            .collect()",
        "            .collect()",
        "review 8: the removal paths no longer refuse a name marked not ours (the entry or a superseded one still records it)",
    ),
    "u5_finish_compares_the_stat_size": (
        "transfer.rs",
        "            if matches!(stamp.size, Some(have) if have != p.wrote) {",
        "            if matches!((src.size, stamp.size), (Some(want), Some(have)) if want != have) {",
        "review 8: the temporary file is compared with the stat size of the source, not with what was written (a source that reports size 0 and has content is refused)",
    ),
}


def apply(name):
    if name not in M:
        sys.exit(f"unknown mutation {name}")
    f, old, new, _ = M[name]
    p = SRC / f
    s = p.read_text()
    edits = old if isinstance(old, list) else [(old, new)]
    for o, _n in edits:
        if s.count(o) != 1:
            sys.exit(f"{name}: the text to mutate occurs {s.count(o)} times in {f} (want exactly 1): the source moved, update mutations")
    BACKUP.mkdir(parents=True, exist_ok=True)
    b = BACKUP / f.replace("/", "__")
    if b.exists():
        sys.exit(f"{b} exists: a mutation is applied already (run `mutate.py restore`)")
    shutil.copy2(p, b)
    for o, n in edits:
        s = s.replace(o, n)
    p.write_text(s)
    print("applied", name)


def restore():
    if not BACKUP.exists():
        return
    for b in sorted(BACKUP.iterdir()):
        shutil.copy2(b, SRC / b.name.replace("__", "/"))
        b.unlink()
    BACKUP.rmdir()
    print("restored")


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else "list"
    if cmd == "list":
        for k, (f, _, _, why) in M.items():
            print(f"{k:32} {f:14} {why}")
    elif cmd == "apply":
        apply(sys.argv[2])
    elif cmd == "restore":
        restore()
    else:
        sys.exit(__doc__)
