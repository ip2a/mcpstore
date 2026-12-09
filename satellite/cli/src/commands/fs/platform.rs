//! The platform boundary of `mcpstore fs`: file modes, the owner-only
//! permission, the no-replace rename and the path limit. The publisher above
//! it is one code path for macOS, Linux and Windows.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

/// Mode of the root and of every directory below it: the owner only.
#[cfg(unix)]
const DIRECTORY_MODE: u32 = 0o700;
#[cfg(unix)]
const FILE_MODE: u32 = 0o600;
#[cfg(unix)]
const ENTRY_MODE: u32 = 0o700;
/// Windows: `CreateDirectoryW` fails beyond this many UTF-16 units.
#[cfg(windows)]
const MAX_DIRECTORY_UNITS: usize = 248;

/// Create `path` as an empty directory; it must not exist.
pub(crate) fn create_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;

        let mut builder = fs::DirBuilder::new();
        builder.mode(DIRECTORY_MODE);
        builder.create(path)?;
    }
    #[cfg(windows)]
    fs::create_dir(path)?;
    owner_only(path)
}

/// Create `path` and whichever of its ancestors are missing.
pub(crate) fn create_dir_all(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;

        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(DIRECTORY_MODE);
        builder.create(path)?;
    }
    #[cfg(windows)]
    fs::create_dir_all(path)?;
    owner_only(path)
}

/// Create `path` with the bytes of one file; it must not exist. Files are
/// not flushed one by one: the registry's journal recovers an interrupted
/// process, and after a power loss a directory that fails verification is
/// reported, never overwritten.
pub(crate) fn create_file(path: &Path, bytes: &[u8], executable: bool) -> io::Result<()> {
    use std::io::Write as _;

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // The mode is on the open call, so no reader sees the file wider than the
    // owner; it is set again below because the umask may clear an owner bit.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(file_mode(executable));
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    set_file_mode(&file, executable)
}

/// Whether a file still has the mode the publisher gave it.
pub(crate) fn mode_matches(metadata: &fs::Metadata, executable: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o777 == file_mode(executable)
    }
    #[cfg(windows)]
    {
        let _ = (metadata, executable);
        true
    }
}

#[cfg(unix)]
fn file_mode(executable: bool) -> u32 {
    if executable {
        ENTRY_MODE
    } else {
        FILE_MODE
    }
}

/// The mode is set on the open file, so a process umask cannot take bits from it.
fn set_file_mode(file: &fs::File, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(file_mode(executable)))
    }
    #[cfg(windows)]
    {
        let _ = (file, executable);
        Ok(())
    }
}

/// Whether a path is a symbolic link, a junction or any other reparse point:
/// none of them is a published file.
pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        metadata.file_type().is_symlink()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
}

/// Rename `from` to `to`, failing instead of replacing when `to` exists.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both strings are NUL-terminated and outlive the call.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

        let from = wide(from)?;
        let to = wide(to)?;
        // SAFETY: both strings are NUL-terminated and outlive the call. With
        // no flag, the call fails when `to` exists.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (from, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform has no rename that refuses to replace its destination",
        ))
    }
}

/// Refuse a path the platform could not address. `relative` uses `/`.
pub(crate) fn check_path(root: &Path, relative: &str) -> Result<(), String> {
    let full = root.join(relative);
    #[cfg(unix)]
    let (length, limit) = (
        full.as_os_str().as_encoded_bytes().len(),
        libc::PATH_MAX as usize - 1,
    );
    #[cfg(windows)]
    let (length, limit) = (
        wide(&full).map_err(|cause| cause.to_string())?.len() - 1,
        MAX_DIRECTORY_UNITS,
    );
    if length >= limit {
        return Err(format!(
            "{relative} below {} needs {length} units; this platform addresses {limit}. Publish \
             below a shorter --out",
            root.display()
        ));
    }
    Ok(())
}

/// Restrict `path` to the current user: the mode on Unix, a protected
/// owner-only ACL on Windows, which the entries created below it inherit.
fn owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(DIRECTORY_MODE))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::{
            GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, ACL,
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            TOKEN_QUERY, TOKEN_USER,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        struct Handle(HANDLE);
        impl Drop for Handle {
            fn drop(&mut self) {
                // SAFETY: the handle was returned by the API that owns it.
                unsafe { CloseHandle(self.0) };
            }
        }
        struct Local(PSECURITY_DESCRIPTOR);
        impl Drop for Local {
            fn drop(&mut self) {
                // SAFETY: the memory was returned by `LocalAlloc`.
                unsafe { LocalFree(self.0) };
            }
        }

        // SAFETY: every call below passes the buffers it asks for, sized as
        // the API reports, and every allocation is released by its guard.
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = Handle(token);
            let mut size = 0u32;
            GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut size);
            let mut buffer = vec![0u8; size as usize];
            if GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let sid = (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid;
            let sid = sid_string(sid)?;
            let sddl = wide_path(format!("D:P(A;OICI;FA;;;{sid})"))?;
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let descriptor = Local(descriptor);
            let mut present = 0i32;
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut defaulted = 0i32;
            if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) == 0
                || present == 0
            {
                return Err(io::Error::other(
                    "the owner-only permission carries no access list",
                ));
            }
            let path = wide(path)?;
            let code = SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl.cast_const(),
                std::ptr::null(),
            );
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code as i32));
            }
            Ok(())
        }
    }
}

/// The current user's SID as the text a security descriptor names it by.
///
/// # Safety
///
/// `sid` must be the SID of a token the caller holds open.
#[cfg(windows)]
unsafe fn sid_string(sid: windows_sys::Win32::Security::PSID) -> io::Result<String> {
    use windows_sys::core::PWSTR;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

    // SAFETY: the caller passes the SID of a token it holds open.
    unsafe {
        let mut text: PWSTR = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut units = 0usize;
        while *text.add(units) != 0 {
            units += 1;
        }
        let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, units));
        LocalFree(text as _);
        Ok(value)
    }
}

#[cfg(windows)]
fn wide_path(text: impl AsRef<std::ffi::OsStr>) -> io::Result<Vec<u16>> {
    wide(Path::new(text.as_ref()))
}

#[cfg(windows)]
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;

    let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL unit",
        ));
    }
    units.push(0);
    Ok(units)
}

/// The pipe a Windows entry hands its envelope over on: the one it made
/// inheritable and named by its number (a handle on Windows, a descriptor on
/// Unix). The entry keeps its own standard input, which this process inherits
/// and reads only when the arguments call for it. The pipe is read through a
/// copy, so a number that is no pipe is refused and nothing of this process is
/// closed by it.
pub(crate) fn inherited_pipe(number: u64) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd as _;

        let descriptor = i32::try_from(number)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "not a file descriptor"))?;
        // SAFETY: `F_DUPFD_CLOEXEC` reads `descriptor` and returns a copy that
        // nothing else owns.
        let copy = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, 0) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `copy` is a fresh descriptor.
        Ok(File::from(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(copy)
        }))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::FromRawHandle as _;
        use std::os::windows::io::RawHandle;
        use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let mut copy = std::ptr::null_mut();
        // SAFETY: the out-pointer refers to an initialised local; both handles
        // are this process's own, and `number` names one it inherited.
        let copied = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                number as RawHandle,
                GetCurrentProcess(),
                &mut copy,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if copied == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `copy` is a handle `DuplicateHandle` created for this
        // process alone.
        Ok(File::from(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(copy)
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::AsRawFd as _;

    use super::inherited_pipe;

    #[test]
    fn an_inherited_pipe_is_read_through_a_copy_of_its_descriptor() {
        let (mut reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"one envelope\n").unwrap();
        drop(writer);
        let mut copy = inherited_pipe(u64::try_from(reader.as_raw_fd()).unwrap()).unwrap();
        let mut read = String::new();
        copy.read_to_string(&mut read).unwrap();
        assert_eq!(read, "one envelope\n");
        drop(copy);
        // The entry's descriptor is still open, and holds nothing more.
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "");
    }

    #[test]
    fn a_number_that_is_no_pipe_is_refused() {
        assert!(inherited_pipe(i32::MAX as u64)
            .unwrap_err()
            .raw_os_error()
            .is_some_and(|code| code == libc::EBADF));
        assert_eq!(
            inherited_pipe(u64::MAX).unwrap_err().to_string(),
            "not a file descriptor"
        );
    }
}
