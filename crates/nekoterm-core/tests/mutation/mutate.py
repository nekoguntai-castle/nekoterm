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
        "        && tail_matches(src, &temp, have, o.resume_check_bytes).await?\n    {\n        start = have;",
        "        && true\n    {\n        start = have;",
        "our temporary file is continued without comparing its tail with the source",
    ),
    "r2_resume_without_identity": (
        "transfer.rs",
        [
            ("        && let Some(p) = temp.lstat().await?.filter(|p| p.kind == FileType::File && is_ours(*rid, p))", "        && let Some(p) = temp.lstat().await?.filter(|p| p.kind == FileType::File)"),
            ("                        Ok(f)\n                            if expect_id\n                                .is_some_and(|e| localfs::file_id(&f).is_some_and(|i| i != e))\n                                || !localfs::is_plain_own_file(&f) =>\n", "                        Ok(f) if false =>\n"),
        ],
        None,
        "a file at our temporary name is continued whatever its identity (a replaced file with the right tail); both the look before and the check on the open handle are removed, either one alone is covered by the other",
    ),
    "r3_resume_any_temp": (
        "transfer.rs",
        "    if let (Some((_, rid)), Some(total)) = (&reuse, size)",
        "    if let (Some((_, rid)), Some(total)) = (&reuse.clone().or(Some((Vec::<u8>::new(), None::<(u64, u64)>))), size)",
        "a remote temporary file is continued even when the ledger has no entry for it (left by an earlier run, or another ledger)",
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
        "    match c.rename(tp.clone(), fp.clone(), false).await {\n        Ok(()) => Ok(true),\n        Err(SftpError::Exists { .. }) => Ok(false),",
        "    match c.rename(tp.clone(), fp.clone(), true).await {\n        Ok(()) => Ok(true),\n        Err(SftpError::Exists { .. }) => Ok(false),",
        "the remote publishing rename replaces whatever is at the final name (a file nobody decided about)",
    ),
    "x8_remote_replace_ignores_decision": (
        "transfer.rs",
        "        Some(i) if !st.matches(&i) || i.kind != FileType::File => return Ok(false),",
        "        Some(i) if i.kind != FileType::File => return Ok(false),",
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
        "                if start == 0 {\n                    run.temps.discard(dst);\n                }\n                return Err(SftpError::AtomicUnavailable {",
        "                return Err(SftpError::AtomicUnavailable {",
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
            ("                && a.file_type() == FileType::File\n            {\n                match c.open_file(p, OpenFlags::WRITE, &Attrs::default()).await {", "            {\n                match c.open_file(p, OpenFlags::WRITE, &Attrs::default()).await {"),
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
        "                    _ if run.temps.is_not_ours(&cand) => bump += 1,",
        "                    _ if false && run.temps.is_not_ours(&cand) => bump += 1,",
        "a temporary name that holds somebody else's file after a failed exchange-back is used (and deleted) again",
    ),
    "t3_exchange_back_error_propagates": (
        "localfs/unix.rs",
        "                    Err(_) => Publish::NotRestored,",
        "                    Err(e) => return Err(e),",
        "a failed exchange-back is an error (nobody is told the other file is at the temporary name)",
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
        "                        Err(e) if localfs::refused_a_link(&e) => fresh(d)?,\n",
        "",
        "a link that replaces our local partial file between the look and the open that continues it fails the file (ELOOP) instead of starting it again",
    ),
    "c2_probe_leftovers_never_swept": (
        "transfer.rs",
        "    for d in temps.take_probes() {\n        match &d {",
        "    for d in Vec::<Dest>::new() {\n        match &d {",
        "probe files left by a lost connection are never removed by a later probe or the end of the transfer",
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
