//! Native single-instance guard, replacing the old desktop shell's plugin.
//!
//! The old app used that plugin to make a second launch focus the running
//! window instead of starting a rival instance (two audio threads fighting over
//! the output device, two copies of the playback snapshot, etc.). With no IPC
//! channel to ask the first instance to come forward, the native contract is
//! simpler and documented: **a second launch exits immediately**; it does not
//! focus the existing window.
//!
//! # How it works
//!
//! * **Windows**: a named mutex in the local session namespace
//!   (`Local\dev.jerimiah.rift-single-instance`) via `CreateMutexW` /
//!   `CloseHandle` from `kernel32` — raw FFI, no extra dependency. The first
//!   process creates and keeps the handle; a second process's `CreateMutexW`
//!   succeeds but reports `ERROR_ALREADY_EXISTS`, and it exits.
//! * **Linux/macOS/BSD**: an advisory `flock(LOCK_EX | LOCK_NB)` on
//!   `<data dir>/.single-instance.lock` (raw `libc` FFI, no dependency). The
//!   kernel releases the lock when the process exits — including a crash — so
//!   no stale lock file can wedge the next launch.
//! * **Other platforms**: the guard always succeeds (no-op); documented
//!   degradation rather than a startup failure on an untested target.
//!
//! # Integration for `main.rs` (the Lead owns that file)
//!
//! Acquire **first**, before creating the window, the backend or any threads,
//! and keep the guard alive for the whole session:
//!
//! ```text
//! fn main() -> anyhow::Result<()> {
//!     let _instance = match single_instance::acquire() {
//!         Ok(instance) => instance,
//!         Err(AcquireError::AlreadyRunning) => {
//!             // Another Rift owns the audio device and library files.
//!             eprintln!("Rift is already running.");
//!             return Ok(());
//!         }
//!         // The guard itself could not be created (unwritable data directory,
//!         // full disk): say so instead of claiming Rift is running.
//!         Err(error @ AcquireError::Unavailable(_)) => anyhow::bail!("{error}"),
//!     };
//!     // ... run the app ...
//! }
//! ```
//!
//! Note the ordering constraint: acquiring after the window/backend exists is
//! still correct, but a second launch would then pay startup cost (window,
//! audio device, runtime threads) only to exit, and would briefly fight the
//! first instance — so acquire before anything expensive.

#[cfg(unix)]
use crate::window_state::default_data_dir;
use crate::window_state::APP_IDENTIFIER;

/// Stable resource name for the guard (suffix last: the same identifier the data
/// directory uses).
pub fn instance_name() -> String {
    #[cfg(windows)]
    {
        // `Local\` = per-session object namespace: two users on one machine each
        // get their own instance, which is what a per-user desktop app wants.
        format!("Local\\{APP_IDENTIFIER}-single-instance")
    }
    #[cfg(not(windows))]
    {
        format!("{APP_IDENTIFIER}-single-instance")
    }
}

/// The lock file used on Unix-like platforms.
#[cfg(unix)]
fn lock_path() -> Option<std::path::PathBuf> {
    default_data_dir()
        .map(|dir| dir.join(".single-instance.lock"))
        .or_else(|| {
            // No resolvable per-user data directory (HOME/XDG_DATA_HOME unset):
            // fall back to the temp directory. The file name must carry the app
            // identifier so it cannot collide with another application's lock in
            // a shared temp directory.
            tracing::warn!(
                "no data directory could be resolved; using the temp directory \
                 for the single-instance lock"
            );
            Some(std::env::temp_dir().join(format!("{APP_IDENTIFIER}-single-instance.lock")))
        })
}

/// Why the single-instance guard could not be taken.
///
/// The two cases need different answers from the caller: `AlreadyRunning` is
/// the ordinary "a second launch exits quietly", while `Unavailable` is an
/// environment fault (the lock file cannot be created or locked — an unwritable
/// or read-only data directory, a full disk, a bad `RIFT_DATA_DIR`). Reporting
/// the latter as "Rift is already running" left the app unable to start with a
/// message that sent the user looking for a process that does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// Another process holds the guard.
    AlreadyRunning,
    /// The guard resource could not be created or locked; the reason is
    /// human-readable and names the resource.
    Unavailable(String),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("Rift is already running."),
            Self::Unavailable(reason) => write!(
                f,
                "Rift could not take its single-instance lock ({reason}). Check that the data \
                 directory is writable, or set RIFT_DATA_DIR to one that is."
            ),
        }
    }
}

impl std::error::Error for AcquireError {}

/// RAII holder of the single-instance lock.
///
/// Acquire it once at the start of the process and keep it alive; dropping it
/// (or the process exiting) releases the lock.
pub struct SingleInstance {
    _guard: platform::Guard,
}

impl SingleInstance {
    /// Try to become the one running instance.
    ///
    /// [`AcquireError::AlreadyRunning`] means another instance holds the lock;
    /// [`AcquireError::Unavailable`] means the platform resource could not be
    /// created. The caller should not start in either case (two writers are
    /// worse than none), but it must report them differently.
    ///
    /// # Errors
    ///
    /// [`AcquireError::AlreadyRunning`] when another process holds the guard;
    /// [`AcquireError::Unavailable`] when the lock file or mutex could not be
    /// created or locked.
    pub fn acquire() -> Result<Self, AcquireError> {
        acquire_platform().map(|guard| Self { _guard: guard })
    }
}

/// Convenience wrapper for [`SingleInstance::acquire`].
///
/// # Errors
///
/// See [`SingleInstance::acquire`].
pub fn acquire() -> Result<SingleInstance, AcquireError> {
    SingleInstance::acquire()
}

fn acquire_platform() -> Result<platform::Guard, AcquireError> {
    #[cfg(windows)]
    {
        platform::Guard::acquire(&instance_name())
    }
    #[cfg(unix)]
    {
        let path = lock_path().ok_or_else(|| {
            AcquireError::Unavailable("no location for the lock file could be resolved".to_owned())
        })?;
        platform::Guard::acquire(&path)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Ok(platform::Guard)
    }
}

#[cfg(windows)]
mod platform {
    use super::AcquireError;
    use std::ffi::c_void;
    use std::ptr;

    /// `CreateMutexW` succeeded but the named object already existed: another
    /// Rift owns it.
    const ERROR_ALREADY_EXISTS: u32 = 183;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            mutex_attributes: *const c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn CloseHandle(object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn SetLastError(error: u32);
    }

    /// Owns the named mutex handle; closing it on drop releases the name.
    pub struct Guard(*mut c_void);

    impl Guard {
        /// Create/open the named mutex.
        ///
        /// `AlreadyRunning` when another process already owns it; `Unavailable`
        /// when the OS refuses to create the object.
        pub fn acquire(name: &str) -> Result<Self, AcquireError> {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            // `GetLastError` after `CreateMutexW` must describe this call, not a
            // previous one; reset it first so a stale value can't fake
            // `ERROR_ALREADY_EXISTS`.
            // SAFETY: no arguments; sets the calling thread's last-error value.
            unsafe { SetLastError(0) };
            // SAFETY: `wide` is a live, NUL-terminated UTF-16 buffer that outlives
            // the call, and a null security-attribute pointer is explicitly
            // allowed by `CreateMutexW`. The returned handle is owned by `Guard`
            // (or closed below) exactly once.
            let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                // The last-error value is read immediately after the failed call,
                // before any other API could overwrite it.
                // SAFETY: no arguments; reads the last-error value set by the
                // failed `CreateMutexW` call above.
                let error = unsafe { GetLastError() };
                tracing::warn!(
                    "could not create the single-instance mutex (Win32 error {error}); \
                     refusing to start a second writer"
                );
                return Err(AcquireError::Unavailable(format!(
                    "could not create the mutex {name:?}: Win32 error {error}"
                )));
            }
            // SAFETY: no arguments; reads the last-error value set by the
            // `CreateMutexW` call above.
            let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            if already_exists {
                // The handle we were given is a reference to the existing
                // object; release our reference and report "busy".
                // SAFETY: `handle` is non-null (checked above) and came from
                // `CreateMutexW`, so this is its matching release; it is not used
                // afterwards.
                unsafe { CloseHandle(handle) };
                return Err(AcquireError::AlreadyRunning);
            }
            Ok(Self(handle))
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a non-null handle created by `CreateMutexW`
                // in `acquire`; `Guard` is its unique owner, and the field is
                // nulled afterwards so a second drop cannot double-close it.
                unsafe { CloseHandle(self.0) };
                self.0 = ptr::null_mut();
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::AcquireError;
    use std::fs::{File, OpenOptions};
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    /// Holds the open lock file; dropping it closes the descriptor, which drops
    /// the flock, so no explicit unlock is needed (and a crash releases it too).
    pub struct Guard {
        _file: File,
    }

    impl Guard {
        /// Open/create `lock_path` and take a non-blocking exclusive lock.
        ///
        /// `AlreadyRunning` only when the kernel says another holder has the
        /// lock (`EWOULDBLOCK`). Every other failure — the directory or file
        /// cannot be created or opened, or `flock` fails for another reason —
        /// is `Unavailable` with the path and OS error, so the caller can tell
        /// the user what is actually wrong.
        pub fn acquire(lock_path: &Path) -> Result<Self, AcquireError> {
            let unavailable = |what: &str, error: &std::io::Error| {
                tracing::warn!("{what} {}: {error}", lock_path.display());
                AcquireError::Unavailable(format!("{what} {}: {error}", lock_path.display()))
            };
            if let Some(parent) = lock_path.parent() {
                // A failure here surfaces through the `open` below, which
                // reports the path the user can act on.
                let _ = std::fs::create_dir_all(parent);
            }
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(lock_path)
                .map_err(|error| unavailable("could not open the lock file", &error))?;
            // SAFETY: `file` owns a valid, open file descriptor for the duration
            // of the call; `flock` only reads that descriptor and never retains
            // it.
            let locked = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0;
            if locked {
                return Ok(Self { _file: file });
            }
            // Read immediately after the failed call, before anything else can
            // overwrite errno.
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                Err(AcquireError::AlreadyRunning)
            } else {
                Err(unavailable("could not lock", &error))
            }
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    /// No-op guard: the platform has no implementation, so a single instance is
    /// not enforced (documented degradation rather than a startup failure).
    pub struct Guard;

    impl Guard {
        pub fn acquire(_resource: &str) -> Result<Self, super::AcquireError> {
            Ok(Self)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// The resource name is derived from the same identifier as the data
    /// directory, so two installations of the same app (not two apps) collide.
    #[test]
    fn the_instance_name_names_the_app_and_is_stable() {
        let name = instance_name();
        assert!(name.contains(APP_IDENTIFIER), "unexpected name: {name}");
        assert_eq!(name, instance_name());
        #[cfg(windows)]
        assert!(
            name.starts_with("Local\\"),
            "the mutex must be per-session: {name}"
        );
    }

    /// Windows: the named mutex is exclusive while a guard is alive and
    /// re-acquirable once it is dropped. Uses a unique per-test name so a real
    /// running Rift (or another test) can't interfere.
    #[cfg(windows)]
    #[test]
    fn the_named_mutex_admits_one_holder_and_releases_on_drop() {
        let name = format!(
            "Local\\{APP_IDENTIFIER}-test-{}-{}",
            std::process::id(),
            unique()
        );
        let first = platform::Guard::acquire(&name).expect("the first holder wins");
        assert!(
            matches!(
                platform::Guard::acquire(&name),
                Err(AcquireError::AlreadyRunning)
            ),
            "a second holder must be refused"
        );
        drop(first);
        assert!(
            platform::Guard::acquire(&name).is_ok(),
            "dropping the guard must release the name"
        );
    }

    /// Unix: flock is exclusive while the file is held and released by closing
    /// it (the kernel also releases it on process death, so no stale lock).
    #[cfg(unix)]
    #[test]
    fn the_lock_file_admits_one_holder_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "rift-single-instance-{}-{}",
            std::process::id(),
            unique()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join(".single-instance.lock");

        let first = platform::Guard::acquire(&path).expect("the first holder wins");
        assert!(
            matches!(
                platform::Guard::acquire(&path),
                Err(AcquireError::AlreadyRunning)
            ),
            "a second holder must be refused as already running"
        );
        drop(first);
        assert!(
            platform::Guard::acquire(&path).is_ok(),
            "dropping the guard must release the lock"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lock file that cannot be created is an environment fault, not a
    /// running instance: it must be reported as `Unavailable` with the path, so
    /// `main` does not print "Rift is already running." for an unwritable data
    /// directory.
    #[cfg(unix)]
    #[test]
    fn an_uncreatable_lock_file_is_unavailable_not_already_running() {
        let dir = std::env::temp_dir().join(format!(
            "rift-single-instance-{}-{}",
            std::process::id(),
            unique()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        // A regular file where the lock's parent directory should be: the lock
        // file cannot be created under it, whatever the user's privileges.
        let blocker = dir.join("not-a-directory");
        std::fs::write(&blocker, b"").expect("create blocker file");
        let path = blocker.join(".single-instance.lock");

        match platform::Guard::acquire(&path) {
            Err(AcquireError::Unavailable(reason)) => {
                assert!(
                    reason.contains("not-a-directory"),
                    "the reason names the path: {reason}"
                );
                let shown = AcquireError::Unavailable(reason).to_string();
                assert!(!shown.contains("already running"), "{shown}");
            }
            Err(AcquireError::AlreadyRunning) => {
                panic!("an uncreatable lock file must not read as a running instance")
            }
            Ok(_) => panic!("the lock cannot be created under a regular file"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // There is deliberately no test of the argument-less `SingleInstance::acquire`
    // here: it locks the *real* data directory, so a test of it would create
    // files in the user's profile (and pass vacuously whenever a real Rift was
    // running). The platform guards above cover the exclusivity it forwards to,
    // against a throwaway path/name.
}
