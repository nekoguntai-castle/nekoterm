//! Windows only: owner-only protection for the data directory and the database file.
//!
//! The `acl` module and `test_support` are a faithful copy of the `acl` module and `test_support`
//! in `crates/nekoterm-core/src/platform/windows.rs` (nekoterm-store does not depend on
//! nekoterm-core). Keep the two in step. The only difference is `OwnedHandle`, a minimal copy of
//! `OwnedHandle` in `crates/nekoterm-core/src/winjob.rs`.

use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};

/// A Win32 handle closed on drop (copy of `nekoterm-core` `winjob::OwnedHandle`).
pub(crate) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    pub(crate) fn new(h: HANDLE) -> OwnedHandle {
        OwnedHandle(h)
    }
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: we own this handle and close it exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Whether `dir` is empty or already NekoTerm's data directory: it holds `nekoterm.db`, or only
/// files the store itself writes (the database, its `-wal`/`-shm`/`-journal` sidecars, and
/// `nekoterm-export-*.json`). `NEKOTERM_DATA_DIR` may name any existing folder, and the protected
/// DACL would lock other users out of it and of everything inheriting from it. An unreadable
/// directory counts as not ours.
fn is_ours(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut only_ours = true;
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name == crate::store::DB_FILE_NAME {
            return true;
        }
        let own = matches!(
            name.as_str(),
            "nekoterm.db-wal"
                | "nekoterm.db-shm"
                | "nekoterm.db-journal"
                | "nekoterm.lock"
                | "nekoterm.handoff"
                | "nekoterm.handoff.tmp"
        ) || (name.starts_with("nekoterm-export-") && name.ends_with(".json"));
        only_ours &= own;
    }
    only_ours
}

/// Give a directory the protected DACL (current user, SYSTEM, Administrators; full control,
/// inheritable so files created inside carry it), but only when it is empty or already NekoTerm's
/// (see `is_ours`); any other directory is left alone and counts as done.
pub(crate) fn try_restrict_dir(path: &Path) -> std::io::Result<()> {
    if is_ours(path) {
        acl::apply(path, true)
    } else {
        Ok(())
    }
}
/// Give a file the protected DACL; a volume without ACL support is accepted as is.
pub(crate) fn try_restrict_file(path: &Path) -> std::io::Result<()> {
    acl::apply(path, false)
}
/// The protected DACL for secret files: three allow ACEs with full control (the user of the
/// process token, SYSTEM, BUILTIN\Administrators; what the user profile carries and what
/// Win32-OpenSSH accepts), with inheritance from the parent blocked.
mod acl {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        AddAccessAllowedAceEx, CreateWellKnownSid, EqualSid, GetLengthSid, GetTokenInformation,
        InitializeAcl, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
        OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_MAX_SID_SIZE,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeInformationW, GetVolumePathNameW, FILE_ALL_ACCESS,
    };
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::OwnedHandle;

    /// `path` as a NUL-terminated wide string in extended-length form (`\\?\C:\...`,
    /// `\\?\UNC\server\share\...`), so the Win32 security calls are not held to MAX_PATH. The
    /// path is made absolute lexically (no file system access); an already prefixed path is kept.
    pub(crate) fn wide_path(path: &Path) -> std::io::Result<Vec<u16>> {
        let abs = std::path::absolute(path)?;
        let mut w: Vec<u16> = abs.as_os_str().encode_wide().collect();
        if w.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains NUL",
            ));
        }
        let bs = u16::from(b'\\');
        let q = u16::from(b'?');
        let dot = u16::from(b'.');
        let prefixed =
            w.len() >= 4 && w[0] == bs && w[1] == bs && (w[2] == q || w[2] == dot) && w[3] == bs;
        if !prefixed {
            let (prefix, skip): (&str, usize) = if w.len() >= 2 && w[0] == bs && w[1] == bs {
                (r"\\?\UNC\", 2)
            } else {
                (r"\\?\", 0)
            };
            let mut ext: Vec<u16> = prefix.encode_utf16().collect();
            ext.extend_from_slice(&w[skip..]);
            w = ext;
        }
        w.push(0);
        Ok(w)
    }

    /// SID bytes, 8-aligned so the buffer can be used as a `PSID`.
    pub(super) struct Sid(Vec<u64>);

    impl Sid {
        pub(super) fn ptr(&self) -> *mut c_void {
            self.0.as_ptr().cast_mut().cast()
        }
        fn len(&self) -> usize {
            // SAFETY: `ptr` points at a valid SID that we filled in.
            unsafe { GetLengthSid(self.ptr()) as usize }
        }
        fn equals(&self, other: &Sid) -> bool {
            // SAFETY: both point at valid SIDs.
            unsafe { EqualSid(self.ptr(), other.ptr()) != 0 }
        }
    }

    fn well_known(kind: i32) -> std::io::Result<Sid> {
        let mut buf = vec![0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: `buf` holds `size` writable bytes; a null domain SID is allowed for these kinds.
        let ok = unsafe {
            CreateWellKnownSid(
                kind,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Sid(buf))
    }

    /// The user SID of the current process token.
    pub(super) fn current_user() -> std::io::Result<Sid> {
        let mut token = std::ptr::null_mut();
        // SAFETY: the pseudo handle is always valid; `token` receives a handle we own.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let token = OwnedHandle::new(token);
        let mut needed = 0u32;
        // SAFETY: a size query with a null buffer; fails with ERROR_INSUFFICIENT_BUFFER and sets `needed`.
        unsafe {
            GetTokenInformation(token.raw(), TokenUser, std::ptr::null_mut(), 0, &mut needed)
        };
        if needed == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `needed` writable, 8-aligned bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.raw(),
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the buffer now holds a TOKEN_USER whose SID points inside `buf`.
        let user_sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `user_sid` is a valid SID inside `buf`.
        let len = unsafe { GetLengthSid(user_sid) } as usize;
        let mut copy = vec![0u64; len.div_ceil(8)];
        // SAFETY: both ranges are `len` bytes and do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(
                user_sid.cast::<u8>(),
                copy.as_mut_ptr().cast::<u8>(),
                len,
            )
        };
        Ok(Sid(copy))
    }

    /// The SIDs that get access, without duplicates (the user may already be SYSTEM).
    fn principals() -> std::io::Result<Vec<Sid>> {
        let mut out: Vec<Sid> = Vec::with_capacity(3);
        for sid in [
            current_user()?,
            well_known(WinLocalSystemSid)?,
            well_known(WinBuiltinAdministratorsSid)?,
        ] {
            if !out.iter().any(|s| s.equals(&sid)) {
                out.push(sid);
            }
        }
        Ok(out)
    }

    pub(super) fn apply(path: &Path, inheritable: bool) -> std::io::Result<()> {
        let sids = principals()?;
        let flags = if inheritable {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        let ace_overhead = std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>();
        let size =
            std::mem::size_of::<ACL>() + sids.iter().map(|s| ace_overhead + s.len()).sum::<usize>();
        let size = size.next_multiple_of(4);
        let mut buf = vec![0u32; size / 4];
        let acl = buf.as_mut_ptr().cast::<ACL>();
        // SAFETY: `buf` is a writable, 4-aligned block of `size` bytes.
        if unsafe { InitializeAcl(acl, size as u32, ACL_REVISION) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        for sid in &sids {
            // SAFETY: `acl` was initialised above with room for every ACE; `sid` is valid.
            if unsafe {
                AddAccessAllowedAceEx(acl, ACL_REVISION, flags, FILE_ALL_ACCESS, sid.ptr())
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        let wide = wide_path(path)?;
        // SAFETY: `wide` is NUL-terminated; `acl` is a valid ACL that outlives the call (the
        // system copies it). Owner, group and SACL are left alone (null).
        let rc = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null_mut(),
            )
        };
        // ERROR_INVALID_FUNCTION / ERROR_NOT_SUPPORTED: the volume has no ACLs (FAT, exFAT, some
        // network shares). Nothing can be set, as with chmod on vfat on Unix, so this is not an error.
        if rc == 1 || rc == 50 {
            return Ok(());
        }
        if rc != 0 {
            // Other codes (access denied on a share, whatever FAT/exFAT returns) are fatal only
            // on a volume that does have persistent ACLs (NTFS, ReFS).
            if matches!(volume_supports_acls(path), Some(false)) {
                return Ok(());
            }
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        Ok(())
    }

    /// Whether the volume holding `path` keeps persistent ACLs (`FILE_PERSISTENT_ACLS`).
    /// `None` when that cannot be determined, which callers treat as "supported".
    pub(super) fn volume_supports_acls(path: &Path) -> Option<bool> {
        let wide = wide_path(path).ok()?;
        let mut root = vec![0u16; 32768];
        // SAFETY: `wide` is NUL-terminated; `root` has the `root.len()` writable u16s we pass.
        if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return None;
        }
        let mut flags = 0u32;
        // SAFETY: `root` is NUL-terminated by the call above; unused outputs are null with size 0.
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(flags & FILE_PERSISTENT_ACLS != 0)
    }
}

/// Read a DACL back, for tests in this crate.
#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::c_void;
    use std::path::Path;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
        SE_DACL_PROTECTED,
    };

    pub(crate) const OBJECT_INHERIT: u8 = 0x1;
    pub(crate) const CONTAINER_INHERIT: u8 = 0x2;
    pub(crate) const INHERITED: u8 = 0x10;
    const SYSTEM_SID: &str = "S-1-5-18";
    const ADMINS_SID: &str = "S-1-5-32-544";

    #[derive(Debug)]
    pub(crate) struct Ace {
        pub kind: u8,
        pub flags: u8,
        pub mask: u32,
        pub sid: String,
    }

    #[derive(Debug)]
    pub(crate) struct Dacl {
        pub protected: bool,
        pub aces: Vec<Ace>,
    }

    fn sid_string(sid: *mut c_void) -> String {
        let mut s: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is a valid SID; on success `s` is a LocalAlloc'd NUL-terminated string.
        assert!(unsafe { ConvertSidToStringSidW(sid, &mut s) } != 0);
        // SAFETY: `s` is NUL-terminated.
        let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
        // SAFETY: `s` has `len` valid u16s.
        let out = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, len) });
        // SAFETY: freeing the buffer ConvertSidToStringSidW allocated.
        unsafe { LocalFree(s.cast()) };
        out
    }

    pub(crate) fn dacl_of(path: &Path) -> Dacl {
        let wide = super::acl::wide_path(path).expect("wide path");
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd: *mut c_void = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; outputs are valid pointers. `sd` is freed below.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(rc, 0, "GetNamedSecurityInfoW");
        let mut control = 0u16;
        let mut rev = 0u32;
        // SAFETY: `sd` came from GetNamedSecurityInfoW.
        assert!(unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) } != 0);
        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `dacl` is valid while `sd` lives; `info` has the size we pass.
        assert!(
            unsafe {
                GetAclInformation(
                    dacl,
                    (&raw mut info).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            } != 0
        );
        let mut aces = Vec::new();
        for i in 0..info.AceCount {
            let mut p: *mut c_void = std::ptr::null_mut();
            // SAFETY: `i` is below the ACE count.
            assert!(unsafe { GetAce(dacl, i, &mut p) } != 0);
            let ace = p.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: the ACE is an ACCESS_ALLOWED_ACE-shaped record followed by its SID.
            let (kind, flags, mask, sid) = unsafe {
                (
                    (*ace).Header.AceType,
                    (*ace).Header.AceFlags,
                    (*ace).Mask,
                    (&raw mut (*ace).SidStart).cast::<c_void>(),
                )
            };
            aces.push(Ace {
                kind,
                flags,
                mask,
                sid: sid_string(sid),
            });
        }
        // SAFETY: freeing the descriptor GetNamedSecurityInfoW allocated.
        unsafe { LocalFree(sd) };
        Dacl {
            protected: control & SE_DACL_PROTECTED != 0,
            aces,
        }
    }

    /// The SIDs a protected secret file must carry, sorted and without duplicates.
    pub(crate) fn expected_sids() -> Vec<String> {
        let user = super::acl::current_user().expect("user sid");
        let mut v = vec![
            sid_string(user.ptr()),
            SYSTEM_SID.to_string(),
            ADMINS_SID.to_string(),
        ];
        v.sort();
        v.dedup();
        v
    }

    pub(crate) fn sorted_sids(d: &Dacl) -> Vec<String> {
        let mut v: Vec<String> = d.aces.iter().map(|a| a.sid.clone()).collect();
        v.sort();
        v
    }
}
