//! Owner-only access for the token file on Windows: a protected DACL with a
//! single entry, full control for the user the recorder runs as. Nothing is
//! inherited from the profile folder, so neither other accounts nor
//! Administrators or SYSTEM are listed. The recorder that starts at boot runs
//! as that same user (the startup task's S4U logon), so it writes and the
//! signed-in app reads the same user's file.
//!
//! The frame rings (`shm::ring_buffer`) get the same list: a section made at
//! boot otherwise admits only SYSTEM, Administrators and the task's own logon
//! session, not the signed-in user's app.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{
    AddAccessAllowedAceEx, GetLengthSid, GetTokenInformation, InitializeAcl,
    InitializeSecurityDescriptor, SetFileSecurityW, SetKernelObjectSecurity,
    SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TokenUser, ACCESS_ALLOWED_ACE, ACL,
    ACL_REVISION, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_DESCRIPTOR, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `SECURITY_DESCRIPTOR_REVISION` (in `Win32_System_SystemServices`, a
/// feature this crate does not otherwise need).
const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

/// The user this process runs as: the `TOKEN_USER` buffer, which holds the SID.
struct CurrentUser {
    // u64s keep the buffer aligned for TOKEN_USER's pointer.
    buffer: Vec<u64>,
}

impl CurrentUser {
    fn get() -> io::Result<Self> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo handle; `token` receives
        // a real handle on success, closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = Self::from_token(token);
        // SAFETY: `token` is the handle opened above, closed once.
        unsafe { CloseHandle(token) };
        result
    }

    fn from_token(token: HANDLE) -> io::Result<Self> {
        let mut needed = 0u32;
        // SAFETY: a size query (no buffer); it fails with "insufficient
        // buffer" and writes the size needed.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buffer` holds at least `needed` bytes and lives in `Self`.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { buffer })
    }

    /// The user's SID; valid while `self` lives.
    fn sid(&self) -> PSID {
        // SAFETY: the buffer was filled by GetTokenInformation(TokenUser) and
        // starts with an aligned TOKEN_USER whose SID points into the buffer.
        unsafe { (*self.buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

/// Gives `path` a protected DACL that allows only the current user (full
/// control): no inherited entries, no other account.
pub(super) fn restrict_to_current_user(path: &Path) -> io::Result<()> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    with_current_user_only(FILE_ALL_ACCESS, |descriptor| {
        // SAFETY: the descriptor and the path live until this returns
        // (Windows copies what it keeps).
        unsafe {
            SetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            )
        }
    })
}

/// The same for an open kernel object (`handle` needs `WRITE_DAC`), with
/// `access` the object's own "full control" mask.
pub(crate) fn restrict_object_to_current_user(handle: HANDLE, access: u32) -> io::Result<()> {
    with_current_user_only(access, |descriptor| {
        // SAFETY: the descriptor lives until this returns; a bad handle fails.
        unsafe {
            SetKernelObjectSecurity(
                handle,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            )
        }
    })
}

/// Calls `apply` (a Windows call: 0 is a failure) with a descriptor whose
/// protected DACL allows only the current user, with `access`.
fn with_current_user_only(
    access: u32,
    apply: impl FnOnce(PSECURITY_DESCRIPTOR) -> i32,
) -> io::Result<()> {
    let user = CurrentUser::get()?;
    let sid = user.sid();
    // SAFETY: `sid` is a valid SID owned by `user`.
    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    // One ACL header and one ACCESS_ALLOWED_ACE whose SidStart is the SID.
    let ace_len = std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>() + sid_len;
    let acl_len = (std::mem::size_of::<ACL>() + ace_len).next_multiple_of(4);
    let acl_size = u32::try_from(acl_len).map_err(|_| io::Error::other("access list too large"))?;
    // u32s keep the ACL DWORD-aligned, as Windows requires.
    let mut acl_buffer = vec![0u32; acl_len / 4];
    let acl = acl_buffer.as_mut_ptr().cast::<ACL>();
    // SAFETY: `acl` points at `acl_len` writable, aligned bytes; `sid` is valid.
    unsafe {
        if InitializeAcl(acl, acl_size, ACL_REVISION) == 0
            || AddAccessAllowedAceEx(acl, ACL_REVISION, NO_INHERITANCE, access, sid) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: SECURITY_DESCRIPTOR is plain data; it is initialised below.
    let mut descriptor: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let descriptor_ptr: PSECURITY_DESCRIPTOR = (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast();
    // SAFETY: the descriptor and the ACL it points to live until `apply`
    // returns (Windows copies what it keeps).
    unsafe {
        if InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION) == 0
            || SetSecurityDescriptorDacl(descriptor_ptr, 1, acl, 0) == 0
            || SetSecurityDescriptorControl(descriptor_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
                == 0
            || apply(descriptor_ptr) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod inspect {
    //! Reads a file's DACL back, for the Windows tests.

    use super::*;
    use windows_sys::Win32::Security::{
        EqualSid, GetAce, GetFileSecurityW, GetKernelObjectSecurity, GetSecurityDescriptorControl,
        GetSecurityDescriptorDacl,
    };

    /// What [`dacl`] reads, for an open kernel object.
    pub(crate) fn object_dacl(handle: HANDLE) -> io::Result<(bool, Vec<bool>)> {
        let mut needed = 0u32;
        // SAFETY: a size query.
        unsafe {
            GetKernelObjectSecurity(
                handle,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        let descriptor: PSECURITY_DESCRIPTOR = buffer.as_mut_ptr().cast();
        // SAFETY: `buffer` holds `needed` bytes.
        if unsafe {
            GetKernelObjectSecurity(
                handle,
                DACL_SECURITY_INFORMATION,
                descriptor,
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        entries(descriptor)
    }

    /// (DACL protected from inheritance, for each entry: whether it is an
    /// "allow" entry for the current user).
    pub(in crate::ipc::token) fn dacl(path: &Path) -> io::Result<(bool, Vec<bool>)> {
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut needed = 0u32;
        // SAFETY: a size query.
        unsafe {
            GetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        let descriptor: PSECURITY_DESCRIPTOR = buffer.as_mut_ptr().cast();
        // SAFETY: `buffer` holds `needed` bytes.
        if unsafe {
            GetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor,
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        entries(descriptor)
    }

    /// `descriptor` points into a buffer the caller keeps until this returns.
    fn entries(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<(bool, Vec<bool>)> {
        let (mut control, mut revision) = (0u16, 0u32);
        let (mut present, mut defaulted) = (0, 0);
        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: the caller filled `descriptor` and keeps it for these reads.
        unsafe {
            if GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) == 0
                || GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)
                    == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let protected = control & SE_DACL_PROTECTED != 0;
        if present == 0 || acl.is_null() {
            return Ok((protected, Vec::new()));
        }
        let user = CurrentUser::get()?;
        // SAFETY: `acl` points into the caller's buffer.
        let count = unsafe { (*acl).AceCount };
        let mut entries = Vec::new();
        for index in 0..u32::from(count) {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: `index` < AceCount; the entry points into the same buffer.
            unsafe {
                if GetAce(acl, index, &mut ace) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
                let is_allow = (*allowed).Header.AceType == 0; // ACCESS_ALLOWED_ACE_TYPE
                let sid: PSID = std::ptr::addr_of_mut!((*allowed).SidStart).cast();
                entries.push(is_allow && EqualSid(sid, user.sid()) != 0);
            }
        }
        Ok((protected, entries))
    }
}
