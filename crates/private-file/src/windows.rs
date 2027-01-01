//! Owners and access control lists.

use std::ffi::c_void;
use std::fs::{File, Metadata};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetTokenInformation, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid,
    WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_CREATION_DISPOSITION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_DATA, OPEN_ALWAYS, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::{Others, Refused};

/// The types of the plain entries of an ACL: who may, and who may not.
const ACCESS_ALLOWED: u8 = 0;
const ACCESS_DENIED: u8 = 1;

/// The rights that change a file, or who can change it.
const CHANGES: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

pub fn create_dir_all(path: &Path) -> io::Result<()> {
    let Err(e) = create_dir(path) else {
        return Ok(());
    };
    if path.is_dir() {
        return Ok(());
    }
    match path.parent() {
        Some(parent) if e.kind() == io::ErrorKind::NotFound => create_dir_all(parent)?,
        _ => return Err(e),
    }
    match create_dir(path) {
        // Someone else created it meanwhile.
        Err(_) if path.is_dir() => Ok(()),
        created => created,
    }
}

fn create_dir(path: &Path) -> io::Result<()> {
    let path = wide(path)?;
    // What is made in it by other means gets the same access.
    let private = Descriptor::private("OICI")?;
    // SAFETY: both pointers are to values that outlive the call, and the
    // path ends with a NUL.
    let ok = unsafe { CreateDirectoryW(path.as_ptr(), &private.attributes()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn create_new(path: &Path) -> io::Result<File> {
    create(path, CREATE_NEW)
}

pub fn open_or_create(path: &Path) -> io::Result<File> {
    create(path, OPEN_ALWAYS)
}

/// Opens a file for writing. Its ACL counts only if this creates it.
fn create(path: &Path, disposition: FILE_CREATION_DISPOSITION) -> io::Result<File> {
    let path = wide(path)?;
    let private = Descriptor::private("")?;
    // SAFETY: both pointers are to values that outlive the call, and the
    // path ends with a NUL.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            // As std shares the files it opens.
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &private.attributes(),
            disposition,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a file handle that was just opened, and nobody else's.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub fn open(path: &Path) -> io::Result<File> {
    File::open(path)
}

pub fn check(file: &File, _: &Metadata, others: Others) -> Result<(), Refused> {
    let me = User::current().map_err(Refused::Io)?;
    let untrusted = |why: &str| Err(Refused::Untrusted(why.to_owned()));

    let (mut owner, mut acl): (PSID, *mut ACL) = (null_mut(), null_mut());
    let mut descriptor = null_mut();
    // SAFETY: the handle is open, and the pointers are to values that
    // outlive the call. `owner` and `acl` point into `descriptor`.
    let error = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if error != ERROR_SUCCESS {
        return Err(Refused::Io(io::Error::from_raw_os_error(error as i32)));
    }
    let _descriptor = Local(descriptor);

    // SAFETY: both are valid SIDs, `owner` for as long as `_descriptor`.
    if owner.is_null() || unsafe { EqualSid(owner, me.sid()) } == 0 {
        return untrusted("it belongs to another user");
    }
    if acl.is_null() {
        return untrusted("everyone can write to it: it has no access control list");
    }
    // SAFETY: a valid ACL for as long as `_descriptor`.
    for i in 0..u32::from(unsafe { (*acl).AceCount }) {
        let mut entry: *mut c_void = null_mut();
        // SAFETY: as above, and `i` is one of its entries.
        if unsafe { GetAce(acl, i, &mut entry) } == 0 {
            return Err(Refused::Io(io::Error::last_os_error()));
        }
        // SAFETY: every entry starts with a header.
        let header = unsafe { entry.cast::<ACE_HEADER>().read_unaligned() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 || header.AceType == ACCESS_DENIED {
            continue;
        }
        if header.AceType != ACCESS_ALLOWED {
            // Entries with conditions and the like, which nobody has on such
            // a file without meaning to.
            return untrusted("its access control list has entries that Baud doesn't understand");
        }
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: an entry of this type is a mask, then a SID that starts at
        // `SidStart` and is as valid as the ACL.
        let (mask, sid) = unsafe {
            (
                (&raw const (*entry).Mask).read_unaligned(),
                (&raw mut (*entry).SidStart).cast::<c_void>(),
            )
        };
        // SAFETY: both are valid SIDs.
        let trusted = unsafe {
            EqualSid(sid, me.sid()) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        };
        if trusted {
            continue;
        }
        if mask & CHANGES != 0 {
            return untrusted("other users can write to it; only you should have access");
        }
        if others == Others::Nothing && mask != 0 {
            return untrusted("other users can reach it; only you should have access");
        }
    }
    Ok(())
}

pub fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// `path` for a system call: absolute, in the form that may be longer than
/// 260 characters, and with a NUL at the end.
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    const SLASH: u16 = b'\\' as u16;
    if path.as_os_str().encode_wide().any(|c| c == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path with a NUL in it",
        ));
    }
    let path: Vec<u16> = std::path::absolute(path)?
        .as_os_str()
        .encode_wide()
        .collect();
    let (prefix, rest) = match path.as_slice() {
        // Already in that form, or a device's.
        [SLASH, SLASH, c, SLASH, ..] if *c == u16::from(b'?') || *c == u16::from(b'.') => {
            ("", &path[..])
        }
        [SLASH, SLASH, share @ ..] => (r"\\?\UNC\", share),
        _ => (r"\\?\", &path[..]),
    };
    Ok(prefix
        .encode_utf16()
        .chain(rest.iter().copied())
        .chain([0])
        .collect())
}

/// Memory to give back with `LocalFree`.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: a system call allocated it for this process to free, and
        // nothing that points into it outlives this.
        unsafe { LocalFree(self.0) };
    }
}

/// A security descriptor.
struct Descriptor(Local);

impl Descriptor {
    /// This user is the owner and the only one with access. `inherit` says
    /// what gets the same inside a directory.
    fn private(inherit: &str) -> io::Result<Self> {
        let me = User::current()?.name()?;
        // P: protected, so that it inherits nothing. FA: full access.
        let text = format!("O:{me}D:P(A;{inherit};FA;;;{me})");
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        // SAFETY: the text ends with a NUL, and both pointers are to values
        // that outlive the call.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Local(descriptor)))
    }

    /// For a call that creates something. Valid for as long as `self`.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

/// The user this process runs as: a `TOKEN_USER` and the SID it points to,
/// in words so that it is aligned.
struct User(Vec<usize>);

impl User {
    fn current() -> io::Result<Self> {
        let mut token: HANDLE = null_mut();
        // SAFETY: the pointer is to a value that outlives the call.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a handle that was just opened, and nobody else's.
        let _token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut len = 0;
        // SAFETY: a length of 0 writes nothing but the length it needs.
        unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len) };
        let words = (len as usize).max(size_of::<TOKEN_USER>());
        let mut user = vec![0usize; words.div_ceil(size_of::<usize>())];
        let size = size_of_val(user.as_slice()) as u32;
        // SAFETY: the buffer has `size` bytes.
        let ok = unsafe {
            GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), size, &mut len)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(user))
    }

    /// Valid for as long as `self`.
    fn sid(&self) -> PSID {
        // SAFETY: `current` filled it with a TOKEN_USER, and it is aligned.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// The SID as text, `S-1-5-...`.
    fn name(&self) -> io::Result<String> {
        let mut text = null_mut();
        // SAFETY: a valid SID, and a pointer to a value that outlives the
        // call.
        if unsafe { ConvertSidToStringSidW(self.sid(), &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _text = Local(text.cast());
        // SAFETY: the call made it a string that ends with a NUL.
        let text = unsafe {
            let len = (0..).take_while(|&i| *text.add(i) != 0).count();
            std::slice::from_raw_parts(text, len)
        };
        Ok(std::ffi::OsString::from_wide(text)
            .to_string_lossy()
            .into_owned())
    }
}
