//! Windows: the server process behind a named pipe, its user and program.
use super::{sha256_limited, PeerProcess, MAX_IMAGE_BYTES};
use nw_analytics_sdk::pipe::Pipe;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};

const ENDED: &str = "The plugin's process has ended";
const CHANGED: &str = "The plugin's process changed while it was being checked; try again";
/// `GetExitCodeProcess` while the process runs.
const STILL_ACTIVE: u32 = 259;
/// The longest path Windows names (in UTF-16 units).
const MAX_PATH_UNITS: usize = 32_768;

/// Holds the process read open, to tell later whether it is still running the
/// same program. (Its id cannot be reused while a handle is open; the pipe
/// holds one too.)
pub(crate) struct Pin {
    process: Option<OwnedHandle>,
    image: Option<PathBuf>,
}

impl Pin {
    pub(crate) fn still_same(&self) -> Result<(), String> {
        let Some(process) = &self.process else {
            return Ok(());
        };
        let mut code = 0u32;
        // SAFETY: `process` is an open process handle and `code` a valid out-place.
        let ok = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) };
        if ok == 0 || code != STILL_ACTIVE {
            return Err(ENDED.to_owned());
        }
        if let Some(image) = &self.image {
            if image_name(process.as_raw_handle()).ok().as_ref() != Some(image) {
                return Err(CHANGED.to_owned());
            }
        }
        Ok(())
    }
}

/// The server process at the other end of a client `pipe`.
pub(crate) fn read_pipe_peer(pipe: &Pipe) -> Result<(PeerProcess, Pin), String> {
    let pid = pipe
        .server_process_id()
        .map_err(|error| format!("Could not tell which process runs this plugin: {error}"))?;
    // SAFETY: plain call; a null result is handled below.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::PermissionDenied {
            // Another user's process: nothing more can be read.
            return Ok((
                other_user(pid),
                Pin {
                    process: None,
                    image: None,
                },
            ));
        }
        return Err(format!("Could not open the plugin's process: {error}"));
    }
    // SAFETY: `raw` is a process handle just opened for us and owned by nothing else.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let same_user = match runs_as_this_user(process.as_raw_handle()) {
        Ok(same) => same,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => false,
        Err(error) => return Err(format!("Could not read the plugin's user: {error}")),
    };
    let mut peer = other_user(pid);
    peer.same_user = same_user;
    let mut image = None;
    if same_user {
        let name = image_name(process.as_raw_handle())
            .map_err(|error| format!("Could not read the plugin's program: {error}"))?;
        if let Ok(file) = File::open(&name) {
            peer.image = final_path(&file).ok();
            peer.image_sha256 = sha256_limited(file, MAX_IMAGE_BYTES).ok().flatten();
        }
        image = Some(name);
    }
    let pin = Pin {
        process: Some(process),
        image,
    };
    pin.still_same()?;
    Ok((peer, pin))
}

fn other_user(pid: u32) -> PeerProcess {
    PeerProcess {
        pid,
        same_user: false,
        image: None,
        image_sha256: None,
        deleted: false,
        image_file: None,
    }
}

/// Whether `process` runs as the same user (token SID) as this one.
fn runs_as_this_user(process: HANDLE) -> io::Result<bool> {
    let theirs = token_user(process)?;
    // SAFETY: the pseudo handle of this process; no preconditions.
    let ours = token_user(unsafe { GetCurrentProcess() })?;
    // SAFETY: both buffers hold a TOKEN_USER written by GetTokenInformation
    // (8-byte aligned), whose SID points into the same buffer, alive here.
    let equal = unsafe {
        let theirs = std::ptr::read(theirs.as_ptr().cast::<TOKEN_USER>());
        let ours = std::ptr::read(ours.as_ptr().cast::<TOKEN_USER>());
        EqualSid(theirs.User.Sid, ours.User.Sid)
    };
    Ok(equal != 0)
}

/// A buffer holding `process`'s `TOKEN_USER`.
fn token_user(process: HANDLE) -> io::Result<Vec<u64>> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a process handle and `token` a valid out-place.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a token handle just opened for us and owned by nothing else.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut length = 0u32;
    // SAFETY: asks only for the size; no buffer is written.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut length,
        )
    };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
    let size = u32::try_from(buffer.len() * 8).map_err(io::Error::other)?;
    // SAFETY: `buffer` has room for `size` bytes, at least `length`.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

/// The program `process` was started from (Win32 form).
fn image_name(process: HANDLE) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; MAX_PATH_UNITS];
    let mut size = u32::try_from(buffer.len()).map_err(io::Error::other)?;
    // SAFETY: `buffer` holds `size` units; flags 0 asks for the Win32 path form.
    if unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let name = buffer
        .get(..size as usize)
        .ok_or_else(|| io::Error::other("program name too long"))?;
    Ok(PathBuf::from(OsString::from_wide(name)))
}

/// The normalised path of an open file (`\\?\C:\...`).
fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; MAX_PATH_UNITS];
    let units = u32::try_from(buffer.len()).map_err(io::Error::other)?;
    // SAFETY: `file` is open and `buffer` holds `units` units; flags 0 are
    // FILE_NAME_NORMALIZED with VOLUME_NAME_DOS.
    let length =
        unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), units, 0) };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let name = buffer
        .get(..length as usize)
        .ok_or_else(|| io::Error::other("path too long"))?;
    Ok(PathBuf::from(OsString::from_wide(name)))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )] // test code
    use super::super::windows_path_key;
    use super::*;
    use nw_analytics_sdk::pipe::Listener;

    fn pipe_name() -> String {
        format!(r"\\.\pipe\nw-provenance-{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn this_process_has_its_own_user() {
        // SAFETY: the pseudo handle of this process.
        assert!(runs_as_this_user(unsafe { GetCurrentProcess() }).unwrap());
    }

    #[test]
    fn a_pipe_served_in_this_process_is_this_user_and_this_program() {
        let name = pipe_name();
        let mut listener = Listener::bind(&name).unwrap();
        let server = std::thread::spawn(move || listener.accept().map(drop));
        let client = Pipe::connect(&name).unwrap();
        assert_eq!(client.server_process_id().unwrap(), std::process::id());

        let (peer, pin) = read_pipe_peer(&client).unwrap();
        assert_eq!(peer.pid, std::process::id());
        assert!(peer.same_user);
        assert!(!peer.deleted);
        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(
            windows_path_key(&peer.image.unwrap().to_string_lossy()),
            windows_path_key(&exe.to_string_lossy())
        );
        assert_eq!(
            peer.image_sha256,
            sha256_limited(File::open(&exe).unwrap(), MAX_IMAGE_BYTES).unwrap()
        );
        pin.still_same().unwrap();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn the_install_folder_is_named_as_the_running_program_is() {
        use super::super::{
            classify, InstallPlaces, InstallSource, OfficialPlugin, Provenance, Receipt,
            ReceiptLookup, SystemFiles, WindowsPlaces, NO_RECEIPT,
        };
        /// The receipt NeuroWatch kept for Motion, if any.
        struct Kept(Option<Receipt>);
        impl ReceiptLookup for Kept {
            fn receipt(&self, plugin: OfficialPlugin, _: Option<&str>) -> Option<Receipt> {
                self.0.clone().filter(|_| plugin == OfficialPlugin::Motion)
            }
        }
        // The local data folder as given, unresolved (Windows runners often
        // name the temporary folder by an 8.3 short name, `RUNNER~1`), and
        // its `Programs` folder not there yet when the places are read.
        let local =
            std::env::temp_dir().join(format!("nw-provenance-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&local).unwrap();
        let places = WindowsPlaces::under(Some(local.clone()));

        let bin = local.join(r"Programs\NeuroWatch Motion\bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("nw-motion.exe");
        std::fs::write(&program, b"MZ").unwrap();
        // Named and hashed as `read_pipe_peer` reads a running program.
        let file = File::open(&program).unwrap();
        let image = final_path(&file).unwrap();
        let hash = sha256_limited(file, MAX_IMAGE_BYTES).unwrap().unwrap();
        let peer = PeerProcess {
            pid: 1234,
            same_user: true,
            image: Some(image),
            image_sha256: Some(hash),
            deleted: false,
            image_file: None,
        };
        let places = InstallPlaces::Windows(places);
        let receipt = Kept(Some(Receipt {
            version: "0.3.2".into(),
            binary_sha256: hash,
        }));
        let expected = Provenance::Official {
            plugin: OfficialPlugin::Motion,
            source: InstallSource::RecorderManaged {
                version: "0.3.2".into(),
            },
        };
        let decided = classify(&peer, "nw.motion", &places, &receipt, &SystemFiles);
        assert_eq!(decided, expected);
        // The folder alone, without NeuroWatch's receipt, is not enough.
        let unrecorded = Provenance::Manual {
            reason: NO_RECEIPT.into(),
        };
        let decided = classify(&peer, "nw.motion", &places, &Kept(None), &SystemFiles);
        assert_eq!(decided, unrecorded);
        let _ = std::fs::remove_dir_all(local);
    }
}
