//! An owner-only DACL for the discovery file on Windows: one ACE granting the current
//! user full access, inheritance from the directory cut off. SYSTEM and administrators
//! lose their inherited entries (an administrator can still take ownership).
#![allow(unsafe_code)]

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{BOOL, PCWSTR, PWSTR};

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

fn os_error(e: windows::core::Error) -> io::Error {
    io::Error::other(e.message())
}

/// Frees memory the system allocated with `LocalAlloc`.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to allocate with
            // LocalAlloc, and it is freed once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

/// The process token's `TOKEN_USER`, in a buffer of u64s so it stays aligned; its SID
/// points into the same buffer.
fn token_user() -> io::Result<Vec<u64>> {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle; `token` receives a handle we
    // close below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(os_error)?;
    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle was opened above and is closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let token = Owned(token);
    let mut needed = 0u32;
    // SAFETY: a size query with no buffer; it fails with ERROR_INSUFFICIENT_BUFFER and
    // sets `needed`.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::other("the process token has no user"));
    }
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer holds `needed` bytes and outlives the call.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .map_err(os_error)?;
    Ok(buffer)
}

/// The user SID of a buffer filled by [`token_user`]; it points into that buffer.
fn user_sid(buffer: &[u64]) -> PSID {
    // SAFETY: `token_user` succeeded, so the buffer starts with a TOKEN_USER.
    unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() }.User.Sid
}

/// A SID in numeric string form (`S-1-5-21-...`), never an SDDL alias.
fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: the caller keeps the SID valid for the call; `text` is LocalAlloc'd.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(os_error)?;
    let _free = Local(text.0.cast());
    // SAFETY: the API returned a NUL-terminated wide string.
    unsafe { text.to_string() }.map_err(|e| io::Error::other(e.to_string()))
}

/// The current process user's SID in string form (`S-1-5-21-...`).
pub(crate) fn current_user_sid() -> io::Result<String> {
    let buffer = token_user()?;
    sid_string(user_sid(&buffer))
}

/// The SDDL this module applies: a protected DACL with one full-access ACE for `sid`.
pub(crate) fn owner_only_sddl(sid: &str) -> String {
    format!("D:P(A;;FA;;;{sid})")
}

/// Replaces the file's DACL with an owner-only, non-inheriting one.
pub(crate) fn restrict_to_current_user(path: &Path) -> io::Result<()> {
    let sid = current_user_sid()?;
    let sddl = wide(std::ffi::OsStr::new(&owner_only_sddl(&sid)));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is NUL-terminated and outlives the call; the descriptor is
    // LocalAlloc'd and freed by `_free`.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(os_error)?;
    let _free = Local(descriptor.0);
    let (mut present, mut defaulted) = (BOOL(0), BOOL(0));
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: the descriptor is valid; `dacl` points into it.
    unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) }
        .map_err(os_error)?;
    if !present.as_bool() || dacl.is_null() {
        return Err(io::Error::other("the owner-only descriptor has no DACL"));
    }
    let name = wide(path.as_os_str());
    // SAFETY: `name` is NUL-terminated; `dacl` is valid while `descriptor` lives.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    Ok(())
}

/// One entry of a file's DACL, read field by field.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Ace {
    pub(crate) kind: u8,
    pub(crate) flags: u8,
    pub(crate) mask: u32,
    /// The trustee, numeric even where SDDL would print an alias such as `LA`.
    pub(crate) sid: String,
    /// `EqualSid` against the current process user.
    pub(crate) is_current_user: bool,
}

/// The file's DACL for tests: whether it is protected from inheritance, and its ACEs.
#[cfg(test)]
pub(crate) fn dacl_entries(path: &Path) -> io::Result<(bool, Vec<Ace>)> {
    use windows::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, EqualSid, GetAce, GetSecurityDescriptorControl,
        SE_DACL_PROTECTED,
    };
    let user = token_user()?;
    let name = wide(path.as_os_str());
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `name` is NUL-terminated; `dacl` points into the LocalAlloc'd descriptor.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _free = Local(descriptor.0);
    if dacl.is_null() {
        return Err(io::Error::other("the file has a null DACL"));
    }
    let (mut control, mut revision) = (0u16, 0u32);
    // SAFETY: the descriptor is valid while `_free` lives.
    unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
        .map_err(os_error)?;
    let protected = control & SE_DACL_PROTECTED.0 != 0;
    // SAFETY: `dacl` is non-null and valid while the descriptor lives.
    let count = unsafe { (*dacl).AceCount };
    let mut aces = Vec::with_capacity(count.into());
    for index in 0..u32::from(count) {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index` is below the ACL's count; `ace` points into the ACL.
        unsafe { GetAce(dacl, index, &mut ace) }.map_err(os_error)?;
        // SAFETY: every ACE starts with an ACE_HEADER.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        let (kind, flags) = (header.AceType, header.AceFlags);
        // Only ACCESS_ALLOWED_ACE_TYPE (0) and ACCESS_DENIED_ACE_TYPE (1) share the
        // layout read below; other kinds are listed without a trustee.
        if kind > 1 {
            aces.push(Ace {
                kind,
                flags,
                mask: 0,
                sid: String::new(),
                is_current_user: false,
            });
            continue;
        }
        // SAFETY: an allowed or denied ACE: header, mask, then the SID at SidStart.
        let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = PSID(std::ptr::addr_of!(allowed.SidStart).cast_mut().cast());
        // SAFETY: both SIDs are valid for the call.
        let is_current_user = unsafe { EqualSid(sid, user_sid(&user)) }.is_ok();
        aces.push(Ace {
            kind,
            flags,
            mask: allowed.Mask,
            sid: sid_string(sid)?,
            is_current_user,
        });
    }
    Ok((protected, aces))
}
