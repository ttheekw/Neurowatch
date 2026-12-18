//! Headroom for camera sockets, recordings, IPC clients and GStreamer wakeups.
//! This is capacity provisioning, not a remedy for a descriptor leak.
//!
//! Also: freed memory goes back to the system (`configure_memory`).

/// How much free memory glibc may keep at the end of each of its pools.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MALLOC_TRIM_THRESHOLD: libc::c_int = 1024 * 1024;
/// Blocks this size and larger get their own mapping, returned when freed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MALLOC_MMAP_THRESHOLD: libc::c_int = 512 * 1024;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
static MEMORY: std::sync::OnceLock<Result<bool, String>> = std::sync::OnceLock::new();

/// Fixes glibc's malloc thresholds. Call first in the process, before threads.
///
/// By default glibc raises both thresholds whenever a program frees a large
/// block (to that block's size, and twice it for trimming, up to 32 and 64 MB).
/// A portal thumbnail or an event snapshot decodes one full-size picture and
/// frees it, so the trim threshold reached 14 MB; from then on each of glibc's
/// per-thread pools (up to 8 per core) kept up to 14 MB of freed video memory.
/// Measured on a Raspberry Pi 3 (2026-12-03, five cameras): 13 MB in use,
/// 209 MB freed and kept, growing about 25 MB an hour into swap. Setting either
/// threshold switches the automatic raising off. GStreamer allocates the video
/// through glibc, so another Rust allocator would not change this.
pub fn configure_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    MEMORY.get_or_init(|| {
        if tuned_by_user(|name| std::env::var(name).ok()) {
            return Ok(false);
        }
        fix_malloc_thresholds().map(|()| true)
    });
}

/// The administrator's own malloc settings win.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tuned_by_user(var: impl Fn(&str) -> Option<String>) -> bool {
    var("MALLOC_TRIM_THRESHOLD_").is_some()
        || var("MALLOC_MMAP_THRESHOLD_").is_some()
        || var("GLIBC_TUNABLES").is_some_and(|tunables| {
            tunables.contains("glibc.malloc.trim_threshold")
                || tunables.contains("glibc.malloc.mmap_threshold")
        })
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn fix_malloc_thresholds() -> Result<(), String> {
    for (name, parameter, value) in [
        (
            "M_TRIM_THRESHOLD",
            libc::M_TRIM_THRESHOLD,
            MALLOC_TRIM_THRESHOLD,
        ),
        (
            "M_MMAP_THRESHOLD",
            libc::M_MMAP_THRESHOLD,
            MALLOC_MMAP_THRESHOLD,
        ),
    ] {
        // SAFETY: mallopt takes two integers and changes only malloc's own settings.
        if unsafe { libc::mallopt(parameter, value) } != 1 {
            return Err(format!("mallopt({name}, {value}) was refused"));
        }
    }
    Ok(())
}

pub fn configure() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    match MEMORY.get() {
        Some(Ok(true)) => tracing::info!(
            trim_threshold = MALLOC_TRIM_THRESHOLD,
            mmap_threshold = MALLOC_MMAP_THRESHOLD,
            "Freed memory is returned to the system (fixed malloc thresholds)"
        ),
        Some(Ok(false)) => {
            tracing::info!("Malloc thresholds left as set in the environment")
        }
        Some(Err(error)) => {
            tracing::warn!(%error, "Could not fix the malloc thresholds: freed memory may be kept")
        }
        None => {}
    }
    #[cfg(windows)]
    match open_files::raise() {
        Ok(limit) => tracing::info!(limit, "Open recording files allowed at a time"),
        Err(error) => tracing::warn!(
            %error,
            "Could not raise the number of files open at a time: more than about 250 \
             cameras may not all record"
        ),
    }
    #[cfg(target_os = "linux")]
    match raise_nofile_soft_limit() {
        Ok((before, after)) => {
            tracing::info!(before, after, "Backend open-file soft limit configured");
        }
        Err(error) => {
            tracing::warn!(%error, "Could not raise the backend open-file soft limit");
        }
    }
}

/// Windows' C library lets a program open 512 files with `fopen`, which is how
/// GStreamer writes recordings: one for each camera, two while a segment
/// changes (measured 2026-12-15: 509, then none). This program carries its own
/// C library; the limit is that of the one GStreamer uses, `ucrtbase.dll`.
#[cfg(windows)]
mod open_files {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW};

    /// The most the C library allows.
    const WANTED: i32 = 8192;

    /// A function of the C library GStreamer uses.
    pub(super) fn c_library(
        name: &std::ffi::CStr,
    ) -> std::io::Result<unsafe extern "system" fn() -> isize> {
        use windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;
        let library: Vec<u16> = "ucrtbase.dll".encode_utf16().chain([0]).collect();
        // SAFETY: a system library by name, from the system folder only; it
        // stays loaded (the handle is never released).
        let module = unsafe {
            LoadLibraryExW(
                library.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `module` is loaded and the name ends with a zero.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .ok_or_else(std::io::Error::last_os_error)
    }

    pub(super) fn raise() -> std::io::Result<i32> {
        let function = c_library(c"_setmaxstdio")?;
        // SAFETY: `int _setmaxstdio(int)` as documented for this library.
        let limit = unsafe {
            let set: unsafe extern "C" fn(i32) -> i32 = std::mem::transmute(function);
            set(WANTED)
        };
        if limit < 0 {
            return Err(std::io::Error::other("refused by the C library"));
        }
        Ok(limit)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn more_than_512_recordings_can_be_open_at_a_time() {
            raise().expect("raise");
            let dir = std::env::temp_dir().join(format!("nw-open-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("dir");
            let mode: Vec<u16> = "wb".encode_utf16().chain([0]).collect();
            // SAFETY: `FILE *_wfopen(const wchar_t *, const wchar_t *)` and
            // `int fclose(FILE *)`, with strings that end with a zero.
            let opened = unsafe {
                let open: unsafe extern "C" fn(*const u16, *const u16) -> *mut std::ffi::c_void =
                    std::mem::transmute(c_library(c"_wfopen").expect("_wfopen"));
                let close: unsafe extern "C" fn(*mut std::ffi::c_void) -> i32 =
                    std::mem::transmute(c_library(c"fclose").expect("fclose"));
                let files: Vec<_> = (0..600)
                    .map(|n| {
                        use std::os::windows::ffi::OsStrExt as _;
                        let path = dir.join(n.to_string());
                        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
                        open(path.as_ptr(), mode.as_ptr())
                    })
                    .filter(|file| !file.is_null())
                    .collect();
                for file in &files {
                    close(*file);
                }
                files.len()
            };
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(opened, 600);
        }
    }
}

#[cfg(target_os = "linux")]
fn raise_nofile_soft_limit() -> std::io::Result<(libc::rlim_t, libc::rlim_t)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is a valid, writable rlimit. No pointers outlive this call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let before = limit.rlim_cur;
    if before < limit.rlim_max {
        // Preserve the administrator's hard limit; no privilege or system-wide
        // change is needed to raise this process's soft limit within it.
        limit.rlim_cur = limit.rlim_max;
        // SAFETY: limit is initialized, and setrlimit only reads it.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((before, limit.rlim_cur))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// Regression (2026-12-03, Raspberry Pi: 209 MB freed and kept): a large block
    /// freed must not teach glibc to keep blocks of that size in its pools.
    #[cfg(target_env = "gnu")]
    #[test]
    fn a_large_block_freed_does_not_raise_the_malloc_thresholds() {
        const CHILD: &str = "NW_TEST_MALLOC_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "resource_limits::tests::a_large_block_freed_does_not_raise_the_malloc_thresholds",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("GLIBC_TUNABLES")
                .env_remove("MALLOC_TRIM_THRESHOLD_")
                .env_remove("MALLOC_MMAP_THRESHOLD_")
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
            return;
        }
        super::configure_memory();
        assert_eq!(super::MEMORY.get(), Some(&Ok(true)));
        // SAFETY: plain malloc/free of blocks this test owns; mallinfo2 only reads.
        // (black_box: the optimizer removes a malloc whose block nothing uses.)
        unsafe {
            // A decoded picture: by default, freeing it raises the mmap threshold to 8 MB.
            let picture = std::hint::black_box(libc::malloc(std::hint::black_box(8 << 20)));
            assert!(!picture.is_null());
            libc::free(picture);
            let before = libc::mallinfo2().hblks;
            // 4 MB is above the fixed 512 kB: still its own mapping, returned when freed.
            let block = std::hint::black_box(libc::malloc(std::hint::black_box(4 << 20)));
            assert!(!block.is_null());
            let mapped = libc::mallinfo2().hblks - before;
            libc::free(block);
            assert_eq!(
                mapped, 1,
                "a 4 MB block came from a pool: the thresholds were raised"
            );
        }
    }

    #[cfg(target_env = "gnu")]
    #[test]
    fn the_administrators_own_malloc_settings_are_left_alone() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert!(!super::tuned_by_user(env(&[])));
        assert!(!super::tuned_by_user(env(&[(
            "GLIBC_TUNABLES",
            "glibc.malloc.arena_max=4"
        )])));
        assert!(super::tuned_by_user(env(&[(
            "GLIBC_TUNABLES",
            "glibc.malloc.trim_threshold=131072"
        )])));
        assert!(super::tuned_by_user(env(&[(
            "MALLOC_MMAP_THRESHOLD_",
            "65536"
        )])));
        assert!(super::tuned_by_user(env(&[(
            "MALLOC_TRIM_THRESHOLD_",
            "65536"
        )])));
    }

    #[test]
    fn raises_only_the_soft_limit_in_a_child_process() {
        const CHILD: &str = "NW_TEST_NOFILE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "resource_limits::tests::raises_only_the_soft_limit_in_a_child_process",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
            return;
        }
        let mut original = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
            0
        );
        let lowered = libc::rlimit {
            rlim_cur: original.rlim_max.min(1024),
            rlim_max: original.rlim_max,
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
        assert_eq!(
            super::raise_nofile_soft_limit().unwrap(),
            (lowered.rlim_cur, original.rlim_max)
        );
        let mut actual = lowered;
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut actual) },
            0
        );
        assert_eq!(actual.rlim_cur, original.rlim_max);
        assert_eq!(actual.rlim_max, original.rlim_max);
        assert_eq!(
            super::raise_nofile_soft_limit().unwrap(),
            (original.rlim_max, original.rlim_max)
        );
    }
}
