//! The Windows probes: read-only, no administrator rights, each bounded.
//! Every failure reads as `None` (not known).

use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Ioctl::{
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, IOCTL_STORAGE_QUERY_PROPERTY,
    STORAGE_PROPERTY_QUERY,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
    SERVICE_QUERY_STATUS, SERVICE_STATUS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::{
    media_from, processes_from_names, schedule_from_schtasks, service_from_state, wide_to_string,
    Drive, Media, Processes, Reading, Request, Schedule, Service, OUTPUT_CAP, SCHEDULE_LIMIT,
    TASK_PATH,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Room for a volume path or a volume GUID path (`MAX_PATH` and more).
const PATH_UNITS: usize = 1024;

/// One round, on the calling (dedicated) thread.
pub fn read(request: &Request) -> Reading {
    lower_priority();
    Reading {
        processes: processes(),
        service: service(),
        schedule: request.read_schedule.then(schedule),
        drives: request
            .drives
            .as_ref()
            .map(|roots| roots.iter().map(|root| drive(root)).collect()),
    }
}

/// Background mode for this thread: lowest CPU, I/O and memory priority,
/// so a round never competes with recording. The thread is the probe's own
/// and ends with the round.
fn lower_priority() {
    // SAFETY: the pseudo handle of the calling thread needs no closing.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

/// Running programs' file names, from a ToolHelp snapshot.
fn processes() -> Option<Processes> {
    // SAFETY: a process snapshot; closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return None;
    }
    // SAFETY: an all-zero PROCESSENTRY32W is valid; dwSize is set below.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut names: Vec<String> = Vec::new();
    // SAFETY: `snapshot` is open and `entry` has its size set.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    let read_any = more;
    // A bound on a list that should end anyway.
    while more && names.len() < 65_536 {
        names.push(wide_to_string(&entry.szExeFile));
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: opened above, not used after this.
    unsafe { CloseHandle(snapshot) };
    read_any.then(|| processes_from_names(&names))
}

/// The Optimize Drives service's state. Connecting to the service manager
/// and asking a service's status are allowed to every signed-in user.
fn service() -> Option<Service> {
    let name = wide(std::ffi::OsStr::new("defragsvc"));
    // SAFETY: local machine, default database; closed below.
    let manager = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT) };
    if manager.is_null() {
        return None;
    }
    // SAFETY: `manager` is open; `name` is NUL-terminated.
    let handle = unsafe { OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS) };
    let state = if handle.is_null() {
        None
    } else {
        // SAFETY: an all-zero SERVICE_STATUS is valid.
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: `handle` is open with SERVICE_QUERY_STATUS.
        let ok = unsafe { QueryServiceStatus(handle, &mut status) } != 0;
        // SAFETY: opened above, not used after this.
        unsafe { CloseServiceHandle(handle) };
        ok.then_some(status.dwCurrentState)
    };
    // SAFETY: opened above, not used after this.
    unsafe { CloseServiceHandle(manager) };
    state.map(service_from_state)
}

/// The scheduled task through `schtasks.exe` (no window, killed after
/// [`SCHEDULE_LIMIT`]); the program from the system folder, not `PATH`.
fn schedule() -> Option<Schedule> {
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let mut command = std::process::Command::new(system.join("System32").join("schtasks.exe"));
    command
        .args(["/query", "/tn", TASK_PATH, "/xml"])
        .creation_flags(CREATE_NO_WINDOW);
    let (code, output) = super::run_bounded(command, SCHEDULE_LIMIT, OUTPUT_CAP)?;
    schedule_from_schtasks(code, &output)
}

/// The kind of drive `root` is on: its volume, a network share or not, and
/// whether the disk has a seek penalty (a hard disk) or not (an SSD).
fn drive(root: &Path) -> Drive {
    let found_on = |volume: String, media: Media| Drive {
        root: root.to_path_buf(),
        volume,
        media,
    };
    let shown = root.display().to_string();
    if super::is_network_path(root) {
        return found_on(shown, Media::Remote);
    }
    let path = wide(root.as_os_str());
    let mut volume = vec![0u16; PATH_UNITS];
    // SAFETY: `path` is NUL-terminated; `volume` holds PATH_UNITS units.
    let found =
        unsafe { GetVolumePathNameW(path.as_ptr(), volume.as_mut_ptr(), PATH_UNITS as u32) } != 0;
    if !found {
        return found_on(shown, Media::Unknown);
    }
    let volume_path = wide_to_string(&volume);
    let volume_wide = wide(std::ffi::OsStr::new(&volume_path));
    // SAFETY: NUL-terminated.
    let drive_type = unsafe { GetDriveTypeW(volume_wide.as_ptr()) };
    let seek_penalty = if media_from(drive_type, None) == Media::Remote {
        None
    } else {
        seek_penalty(&volume_wide)
    };
    found_on(volume_path, media_from(drive_type, seek_penalty))
}

/// `DEVICE_SEEK_PENALTY_DESCRIPTOR` with its BOOLEAN as a byte.
#[repr(C)]
#[derive(Default)]
struct SeekPenalty {
    _version: u32,
    size: u32,
    incurs: u8,
}

/// Ask the volume's disk whether it has a seek penalty. The volume is
/// opened with no access rights, which any user may do; the query needs
/// none.
fn seek_penalty(volume_path: &[u16]) -> Option<bool> {
    let mut name = vec![0u16; PATH_UNITS];
    // SAFETY: `volume_path` is NUL-terminated; `name` holds PATH_UNITS units.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(
            volume_path.as_ptr(),
            name.as_mut_ptr(),
            PATH_UNITS as u32,
        )
    } != 0;
    if !ok {
        return None;
    }
    // `\\?\Volume{…}\` opens the volume without its last backslash.
    let mut device = wide_to_string(&name);
    while device.ends_with('\\') {
        device.pop();
    }
    let device = wide(std::ffi::OsStr::new(&device));
    // SAFETY: NUL-terminated name; no security attributes or template.
    let handle = unsafe {
        CreateFileW(
            device.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut answer = SeekPenalty::default();
    let mut returned: u32 = 0;
    // SAFETY: `handle` is open; the buffers are the sizes given; synchronous.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&mut answer as *mut SeekPenalty).cast(),
            std::mem::size_of::<SeekPenalty>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    } != 0;
    // SAFETY: opened above, not used after this.
    unsafe { CloseHandle(handle) };
    // The answer must have reached the flag.
    let complete = returned as usize > std::mem::offset_of!(SeekPenalty, incurs)
        && answer.size as usize > std::mem::offset_of!(SeekPenalty, incurs);
    (ok && complete).then_some(answer.incurs != 0)
}
