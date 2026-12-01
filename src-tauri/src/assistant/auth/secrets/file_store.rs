//! The CLAI credentials file, `<clai home>/credentials/credentials.json`,
//! used for secrets the system keyring cannot hold.
//!
//! Format: `{"version":1,"entries":{<service>:{<ref>:<secret>|null}}}`; a
//! `null` is a tombstone (deleted while the keyring was unreachable). The
//! directory and the file are owner-only, never symlinks, and every write
//! replaces the file atomically. A file this code cannot parse is never
//! overwritten.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::SecretError;

pub(crate) const FILE_NAME: &str = "credentials.json";
const VERSION: u32 = 1;

/// What the file says about one ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileEntry {
    Live(String),
    Tombstone,
    Absent,
}

type Entries = BTreeMap<String, BTreeMap<String, Option<String>>>;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    entries: Entries,
}

#[derive(Deserialize)]
struct VersionOnly {
    version: u32,
}

pub(crate) struct FileStore {
    dir: PathBuf,
    #[cfg(test)]
    pub(super) fail_remove_after_unlink: Option<bool>,
    /// Serialises read-modify-write within the process (CLAI is single
    /// instance, so no other process writes the file).
    lock: Mutex<()>,
}

impl FileStore {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            #[cfg(test)]
            fail_remove_after_unlink: None,
            lock: Mutex::new(()),
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    pub(crate) fn entry(&self, service: &str, secret_ref: &str) -> Result<FileEntry, SecretError> {
        let _guard = self.lock();
        let document = self.load()?;
        Ok(
            match document
                .entries
                .get(service)
                .and_then(|refs| refs.get(secret_ref))
            {
                Some(Some(secret)) => FileEntry::Live(secret.clone()),
                Some(None) => FileEntry::Tombstone,
                None => FileEntry::Absent,
            },
        )
    }

    /// Stores `Some(secret)`, or a tombstone for `None`.
    pub(crate) fn put(
        &self,
        service: &str,
        secret_ref: &str,
        secret: Option<&str>,
    ) -> Result<(), SecretError> {
        let _guard = self.lock();
        let mut document = self.load()?;
        document
            .entries
            .entry(service.to_string())
            .or_default()
            .insert(secret_ref.to_string(), secret.map(str::to_string));
        self.save(&document)
    }

    /// Forgets the ref; the file is deleted once it holds nothing.
    pub(crate) fn remove(&self, service: &str, secret_ref: &str) -> Result<(), SecretError> {
        let _guard = self.lock();
        let mut document = self.load()?;
        let Some(refs) = document.entries.get_mut(service) else {
            return Ok(());
        };
        if refs.remove(secret_ref).is_none() {
            return Ok(());
        }
        if refs.is_empty() {
            document.entries.remove(service);
        }
        #[cfg(test)]
        if let Some(after_unlink) = self.fail_remove_after_unlink {
            if after_unlink {
                self.save(&document)?;
            }
            return Err(self.io_error("deleted", &io::Error::other("synthetic cleanup failure")));
        }
        self.save(&document)
    }

    /// The refs the file holds, live or tombstoned, per service.
    pub(crate) fn refs(&self) -> Result<Vec<(String, String)>, SecretError> {
        let _guard = self.lock();
        Ok(self
            .load()?
            .entries
            .into_iter()
            .flat_map(|(service, refs)| {
                refs.into_keys()
                    .map(move |secret_ref| (service.clone(), secret_ref))
            })
            .collect())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn load(&self) -> Result<Document, SecretError> {
        let Some(text) =
            platform::read(&self.dir).map_err(|error| self.io_error("read", &error))?
        else {
            return Ok(Document {
                version: VERSION,
                entries: Entries::new(),
            });
        };
        let invalid = |error: serde_json::Error| SecretError::File {
            path: self.path(),
            // Category and position only: serde's message can quote content.
            problem: format!(
                "is not valid ({:?} error at line {} column {})",
                error.classify(),
                error.line(),
                error.column()
            ),
        };
        let version = serde_json::from_str::<VersionOnly>(&text)
            .map_err(invalid)?
            .version;
        if version != VERSION {
            return Err(SecretError::File {
                path: self.path(),
                problem: format!("has version {version}, which this version of CLAI cannot read"),
            });
        }
        serde_json::from_str(&text).map_err(invalid)
    }

    fn save(&self, document: &Document) -> Result<(), SecretError> {
        if document.entries.is_empty() {
            return platform::delete(&self.dir).map_err(|error| self.io_error("deleted", &error));
        }
        let bytes = serde_json::to_vec_pretty(document).map_err(|error| SecretError::File {
            path: self.path(),
            problem: format!("could not be encoded ({:?})", error.classify()),
        })?;
        platform::write(&self.dir, &bytes).map_err(|error| self.io_error("written", &error))
    }

    fn io_error(&self, done: &str, error: &io::Error) -> SecretError {
        SecretError::File {
            path: self.path(),
            problem: format!("could not be {done}: {error}"),
        }
    }
}

fn refuse(path: &Path, found: &str, expected: &str) -> io::Error {
    io::Error::other(format!(
        "{} is {found}, not a {expected}; CLAI does not follow it",
        path.display()
    ))
}

#[cfg(unix)]
mod platform {
    //! Handle-relative: the directory is opened once without following
    //! symlinks and every later step names files relative to that handle,
    //! so a path swapped for a symlink mid-operation cannot redirect it.

    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::OwnedFd;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::{refuse, FILE_NAME};

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    /// Opens the credentials directory; with `create`, makes it (0700) if
    /// missing and narrows it to 0700 if it is wider.
    fn open_dir(dir: &Path, create: bool) -> io::Result<Option<OwnedFd>> {
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Err(io::Error::other(format!("{} has no parent", dir.display())));
        };
        let parent = match rustix::fs::open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(parent) => parent,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if create {
            match rustix::fs::mkdirat(&parent, name, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        match rustix::fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Directory => {}
            Ok(_) => return Err(refuse(dir, "a symbolic link or file", "directory")),
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let handle = rustix::fs::openat(&parent, name, DIR_FLAGS, Mode::empty())?;
        if create {
            let mode = Mode::from_raw_mode(rustix::fs::fstat(&handle)?.st_mode);
            if mode.intersects(Mode::RWXG | Mode::RWXO) {
                rustix::fs::fchmod(&handle, Mode::RWXU)?;
            }
        }
        Ok(Some(handle))
    }

    pub(super) fn read(dir: &Path) -> io::Result<Option<String>> {
        let Some(handle) = open_dir(dir, false)? else {
            return Ok(None);
        };
        match rustix::fs::statat(&handle, FILE_NAME, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
            Ok(_) => {
                return Err(refuse(
                    &dir.join(FILE_NAME),
                    "a symbolic link or directory",
                    "file",
                ))
            }
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(rustix::fs::openat(
            &handle,
            FILE_NAME,
            flags,
            Mode::empty(),
        )?);
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(Some(text))
    }

    /// Temp file created 0600 next to the target, written, synced, renamed
    /// over it, then the directory synced so the rename is durable.
    pub(super) fn write(dir: &Path, bytes: &[u8]) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let handle = open_dir(dir, true)?.expect("created");
        let temp = format!(
            ".{FILE_NAME}.{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(rustix::fs::openat(
            &handle,
            &temp,
            flags,
            Mode::RUSR | Mode::WUSR,
        )?);
        let written = (|| {
            // The umask can only have narrowed 0600; make it exact.
            rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            rustix::fs::renameat(&handle, &temp, &handle, FILE_NAME)?;
            Ok::<(), io::Error>(())
        })();
        if let Err(error) = written {
            let _ = rustix::fs::unlinkat(&handle, &temp, AtFlags::empty());
            return Err(error);
        }
        rustix::fs::fsync(&handle)?;
        Ok(())
    }

    pub(super) fn delete(dir: &Path) -> io::Result<()> {
        let Some(handle) = open_dir(dir, false)? else {
            return Ok(());
        };
        match rustix::fs::unlinkat(&handle, FILE_NAME, AtFlags::empty()) {
            Ok(()) => Ok(rustix::fs::fsync(&handle)?),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(windows)]
mod platform {
    //! The directory and the file get a protected DACL granting full
    //! control to the current user only. Failing to build or apply it
    //! fails the write; nothing is written without it.

    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_SUCCESS, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::{refuse, FILE_NAME};

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// The current user's SID, as `S-1-5-21-...`.
    pub(super) fn current_user_sid() -> io::Result<String> {
        // SAFETY: each call gets valid out-pointers; the token handle is
        // closed and the SID string freed before returning.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut length = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut length);
            // u64 elements keep TOKEN_USER's pointer alignment.
            let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            );
            let error = io::Error::last_os_error();
            CloseHandle(token);
            if ok == 0 {
                return Err(error);
            }
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sid)
        }
    }

    /// A self-relative security descriptor with one protected ACE: full
    /// control for the current user, inherited by children for a directory.
    struct OwnerOnly(PSECURITY_DESCRIPTOR);

    impl OwnerOnly {
        fn new(directory: bool) -> io::Result<Self> {
            let inherit = if directory { "OICI" } else { "" };
            Self::from_sddl(&format!("D:P(A;{inherit};FA;;;{})", current_user_sid()?))
        }

        fn from_sddl(sddl: &str) -> io::Result<Self> {
            let sddl = wide(std::ffi::OsStr::new(sddl));
            let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated; the descriptor is freed on drop.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(descriptor))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
                    .expect("small struct"),
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }

        /// Replaces `path`'s DACL with this one, not inheriting from above.
        fn apply(&self, path: &Path) -> io::Result<()> {
            let mut present = 0;
            let mut defaulted = 0;
            let mut acl: *mut ACL = std::ptr::null_mut();
            // SAFETY: the descriptor is valid while `self` lives.
            if unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut acl, &mut defaulted) }
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            let path = wide(path.as_os_str());
            // SAFETY: `path` is NUL-terminated and `acl` points into the descriptor.
            let status = unsafe {
                SetNamedSecurityInfoW(
                    path.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    acl,
                    std::ptr::null(),
                )
            };
            if status != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            Ok(())
        }
    }

    impl Drop for OwnerOnly {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.0) };
        }
    }

    fn check_dir(dir: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(true),
            Ok(_) => Err(refuse(
                dir,
                "a symbolic link, junction or file",
                "directory",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn read(dir: &Path) -> io::Result<Option<String>> {
        if !check_dir(dir)? {
            return Ok(None);
        }
        let path = dir.join(FILE_NAME);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
            Ok(_) => return Err(refuse(&path, "a symbolic link or directory", "file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let mut text = String::new();
        fs::File::open(&path)?.read_to_string(&mut text)?;
        Ok(Some(text))
    }

    pub(super) fn create_private_dir(dir: &Path) -> io::Result<()> {
        let security = OwnerOnly::new(true)?;
        let attributes = security.attributes();
        let path = wide(dir.as_os_str());
        // SAFETY: both the terminated path and the descriptor live through creation.
        if unsafe { CreateDirectoryW(path.as_ptr(), &attributes) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::AlreadyExists && check_dir(dir)? {
            return security.apply(dir);
        }
        Err(error)
    }

    pub(super) fn write(dir: &Path, bytes: &[u8]) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        create_private_dir(dir)?;
        let file_security = OwnerOnly::new(false)?;
        let attributes = file_security.attributes();
        let temp = dir.join(format!(
            ".{FILE_NAME}.{}-{}.tmp",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let temp_wide = wide(temp.as_os_str());
        // SAFETY: the path is NUL-terminated and `attributes` points to a
        // descriptor `file_security` keeps alive across the call.
        let handle = unsafe {
            CreateFileW(
                temp_wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle this function owns from here on.
        let mut file = unsafe { fs::File::from_raw_handle(handle) };
        let written = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, dir.join(FILE_NAME))
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }

    pub(super) fn delete(dir: &Path) -> io::Result<()> {
        if !check_dir(dir)? {
            return Ok(());
        }
        match fs::remove_file(dir.join(FILE_NAME)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// The DACL of `path` in SDDL, for tests.
    #[cfg(test)]
    pub(super) fn dacl_sddl(path: &Path) -> io::Result<String> {
        use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
        let path = wide(path.as_os_str());
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: valid out-pointers; the descriptor is freed below.
        let status = unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let sddl = dacl_to_sddl(descriptor);
        // SAFETY: allocated by GetNamedSecurityInfoW.
        unsafe { LocalFree(descriptor) };
        sddl
    }

    /// `sddl` as Windows writes it back (well-known SIDs abbreviated, such
    /// as `LA` for the built-in Administrator), for comparing with
    /// [`dacl_sddl`].
    #[cfg(test)]
    pub(super) fn normalized_sddl(sddl: &str) -> io::Result<String> {
        let descriptor = OwnerOnly::from_sddl(sddl)?;
        dacl_to_sddl(descriptor.0)
    }

    #[cfg(test)]
    fn dacl_to_sddl(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<String> {
        use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: `descriptor` is valid; the string is freed below.
        unsafe {
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                std::ptr::null_mut(),
            );
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sddl = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sddl)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, FileStore) {
        let home = tempfile::tempdir().unwrap();
        let store = FileStore::new(home.path().join("credentials"));
        (home, store)
    }

    #[test]
    fn entries_round_trip_and_the_file_goes_when_empty() {
        let (_home, store) = fixture();
        assert_eq!(store.entry("svc", "a").unwrap(), FileEntry::Absent);
        store.remove("svc", "a").unwrap();
        assert!(!store.path().exists(), "removing nothing creates no file");

        store.put("svc", "a", Some("secret-a")).unwrap();
        store.put("svc", "b", None).unwrap();
        store.put("other", "a", Some("secret-c")).unwrap();
        assert_eq!(
            store.entry("svc", "a").unwrap(),
            FileEntry::Live("secret-a".into())
        );
        assert_eq!(store.entry("svc", "b").unwrap(), FileEntry::Tombstone);
        assert_eq!(
            store.entry("other", "a").unwrap(),
            FileEntry::Live("secret-c".into())
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(store.path()).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "version": 1,
                "entries": {"svc": {"a": "secret-a", "b": null}, "other": {"a": "secret-c"}}
            })
        );

        for (service, secret_ref) in [("svc", "a"), ("svc", "b"), ("other", "a")] {
            store.remove(service, secret_ref).unwrap();
        }
        assert!(!store.path().exists());
        assert!(store.path().parent().unwrap().is_dir());
    }

    #[test]
    fn a_corrupt_or_newer_file_is_never_overwritten() {
        let (_home, store) = fixture();
        store.put("svc", "a", Some("secret-a")).unwrap();
        for content in [
            "{\"version\":1,\"entries\":{\"svc\":{\"a\":\"sk-leak",
            "{\"version\":2,\"entries\":{}}",
            "{\"version\":1,\"entries\":{},\"extra\":\"sk-leak\"}",
            "{\"version\":1,\"entries\":{\"svc\":{\"a\":42}}}",
        ] {
            std::fs::write(store.path(), content).unwrap();
            for result in [
                store.entry("svc", "a").map(|_| ()),
                store.put("svc", "b", Some("new")),
                store.put("svc", "b", None),
                store.remove("svc", "a"),
            ] {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains(&store.path().display().to_string()),
                    "{error}"
                );
                assert!(!error.contains("sk-leak"), "{error}");
            }
            assert_eq!(std::fs::read_to_string(store.path()).unwrap(), content);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_and_file_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (home, store) = fixture();
        let dir = home.path().join("credentials");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        store.put("svc", "a", Some("secret-a")).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&store.path()), 0o600);
        // Only the file is left: the temp file was renamed over it.
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(FILE_NAME)]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_refused_and_left_alone() {
        let (home, store) = fixture();
        let elsewhere = home.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, home.path().join("credentials")).unwrap();
        assert!(store.put("svc", "a", Some("secret-a")).is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        let (home, store) = fixture();
        let dir = home.path().join("credentials");
        std::fs::create_dir(&dir).unwrap();
        let target = home.path().join("target.json");
        std::fs::write(&target, "{\"version\":1,\"entries\":{}}").unwrap();
        std::os::unix::fs::symlink(&target, store.path()).unwrap();
        assert!(store.entry("svc", "a").is_err());
        assert!(store.put("svc", "a", Some("secret-a")).is_err());
        assert!(std::fs::symlink_metadata(store.path())
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "{\"version\":1,\"entries\":{}}"
        );
    }

    /// Readback of the DACL the write applied: protected, one ACE, full
    /// control for the current user.
    #[cfg(windows)]
    #[test]
    fn the_directory_and_file_are_owner_only() {
        let (home, store) = fixture();
        let dir = home.path().join("credentials");
        platform::create_private_dir(&dir).unwrap();
        let sid = platform::current_user_sid().unwrap();
        let assert_dacl = |path: &Path, inherit: &str| {
            let actual = platform::dacl_sddl(path).unwrap();
            let expected =
                platform::normalized_sddl(&format!("D:P(A;{inherit};FA;;;{sid})")).unwrap();
            let (flags, aces) = actual.strip_prefix("D:").unwrap().split_once('(').unwrap();
            assert!(flags.contains('P'), "{actual}");
            let expected_aces = &expected[expected.find('(').unwrap()..];
            assert_eq!(format!("({aces}"), expected_aces, "{actual} vs {expected}");
        };
        assert_dacl(&dir, "OICI");
        store.put("svc", "a", Some("secret-a")).unwrap();
        assert_dacl(&store.path(), "");
    }
}
