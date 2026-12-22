//! The backend's logs.
//!
//! * **Service log**: standard output, which the service manager writes to
//!   `<state>/logs/service.log` (or the systemd journal). `RUST_LOG`
//!   replaces its filter ([`default_log_filter`]); `NW_LOG_JSON` makes it
//!   JSON.
//! * **Debug log**, while extended debug logging is on (`debug.extended`,
//!   Settings → Debug): `<state>/logs/backend-debug.log` ([`debug_log_path`]),
//!   at most [`DEBUG_LOG_FILES`] files of [`DEBUG_LOG_MAX_BYTES`] each. It
//!   holds the backend's own debug lines, with thread names and ids;
//!   GStreamer's messages down to `debug.gst_log` ([`gst_threshold`]; they
//!   reach the service log too, warnings and errors only); and the reports of
//!   [`crate::debug_monitor`] (resources, stalls). [`apply`] switches it on
//!   and off at once, without a restart.
//!
//! * **Service log file** under systemd (2026-11-26): there the service log
//!   goes to the journal, which some machines keep only briefly (a Raspberry
//!   Pi kept one hour, so a recording failure overnight left no trace), so
//!   the same lines also go to `<state>/logs/service.log` ([`service_log_path`]),
//!   at most [`SERVICE_LOG_FILES`] files of [`SERVICE_LOG_MAX_BYTES`] each.
//!
//! A `GST_DEBUG` set in the environment leaves GStreamer's logging to it.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{fmt, reload, EnvFilter, Layer as _, Registry};

use crate::config::DebugConfig;

/// Largest debug log file before it is rotated.
pub const DEBUG_LOG_MAX_BYTES: u64 = 25 * 1024 * 1024;
/// Debug log files kept: the current one and its rotated predecessors.
pub const DEBUG_LOG_FILES: usize = 4;
/// Largest service log file (under systemd) before it is rotated.
pub const SERVICE_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Service log files kept under systemd: 50 MB at most.
pub const SERVICE_LOG_FILES: usize = 5;

/// Whether the service log also goes to its own file: when standard output
/// is the systemd journal (`JOURNAL_STREAM` set), which may keep little.
pub fn service_file_wanted(journal_stream: Option<&std::ffi::OsStr>) -> bool {
    journal_stream.is_some_and(|value| !value.is_empty())
}

/// The file a service started without a service manager (Windows, Linux
/// without a user manager) writes its log to, *instead of* standard output:
/// `NW_SERVICE_LOG_FILE`, set by whoever starts it. A redirect of standard
/// output into one file would grow for ever; written here, the log rotates by
/// size.
pub fn own_service_log(value: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// Of one GStreamer message (the same place in its code), at most this many
/// lines reach the log in [`GST_REPEAT_WINDOW`]; the rest are counted. A
/// camera whose stream the parser cannot follow can make it warn for every
/// picture, on streaming threads.
pub const GST_REPEAT_LIMIT: u32 = 5;
pub const GST_REPEAT_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// What to do with one more line of a repeating message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    Log,
    /// Log it, and say that this many like it were left out before.
    LogAfter(u32),
    /// Log it, and say that more like it are left out for now.
    LogLast,
    LeaveOut,
}

/// Counts lines by where they come from.
#[derive(Default)]
pub struct Repeats {
    places: std::collections::HashMap<(usize, u32), (std::time::Instant, u32)>,
}

impl Repeats {
    /// One more line from `place` at `now`.
    pub fn line(&mut self, place: (usize, u32), now: std::time::Instant) -> Repeat {
        if self.places.len() > 512 {
            self.places.clear();
        }
        let entry = self.places.entry(place).or_insert((now, 0));
        let mut left_out = 0;
        if now.duration_since(entry.0) >= GST_REPEAT_WINDOW {
            left_out = entry.1.saturating_sub(GST_REPEAT_LIMIT);
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
        match entry.1 {
            1 if left_out > 0 => Repeat::LogAfter(left_out),
            count if count < GST_REPEAT_LIMIT => Repeat::Log,
            GST_REPEAT_LIMIT => Repeat::LogLast,
            _ => Repeat::LeaveOut,
        }
    }
}

static EXTENDED: AtomicBool = AtomicBool::new(false);
static CONTROL: OnceLock<Control> = OnceLock::new();

struct Control {
    debug_filter: reload::Handle<EnvFilter, Registry>,
    debug_file: Arc<Mutex<RotatingFile>>,
    /// The settings last applied, so a repeat does nothing.
    applied: Mutex<Option<DebugConfig>>,
    /// GStreamer's log reaches ours (once GStreamer is initialized, unless
    /// `GST_DEBUG` is set).
    gst_bridge: OnceLock<bool>,
}

/// Extended debug logging is on.
pub fn extended() -> bool {
    EXTENDED.load(Ordering::Relaxed)
}

/// Set up the service log and the (still closed) debug log, then apply
/// `debug`. Call once, first thing; GStreamer's part follows in [`apply`]
/// once GStreamer is initialized.
pub fn init(debug: &DebugConfig) {
    let service_filter = std::env::var("RUST_LOG")
        .ok()
        .map(|value| normalize_env_filter(&value))
        .and_then(|value| EnvFilter::try_new(value).ok())
        .unwrap_or_else(|| EnvFilter::new(default_log_filter()));
    let file_filter = std::env::var("RUST_LOG")
        .ok()
        .map(|value| normalize_env_filter(&value))
        .and_then(|value| EnvFilter::try_new(value).ok())
        .unwrap_or_else(|| EnvFilter::new(default_log_filter()));
    let own_file = own_service_log(std::env::var_os("NW_SERVICE_LOG_FILE").as_deref());
    let file_path = own_file.clone().or_else(|| {
        service_file_wanted(std::env::var_os("JOURNAL_STREAM").as_deref()).then(service_log_path)
    });
    let mut layers = Vec::new();
    let mut to_file = false;
    if let Some(path) = file_path {
        let mut file = RotatingFile::new(path, SERVICE_LOG_MAX_BYTES, SERVICE_LOG_FILES);
        if file.open().is_ok() {
            to_file = true;
            layers.push(
                fmt::layer()
                    .with_ansi(false)
                    .with_writer(DebugWriter(Arc::new(Mutex::new(file))))
                    .with_filter(file_filter)
                    .boxed(),
            );
        }
    }
    // Standard output too, unless the log has its own file instead of it
    // (and that file could be opened).
    if own_file.is_none() || !to_file {
        layers.push(if std::env::var("NW_LOG_JSON").is_ok() {
            fmt::layer().json().with_filter(service_filter).boxed()
        } else {
            fmt::layer().pretty().with_filter(service_filter).boxed()
        });
    }
    let debug_file = Arc::new(Mutex::new(RotatingFile::new(
        debug_log_path(),
        DEBUG_LOG_MAX_BYTES,
        DEBUG_LOG_FILES,
    )));
    let (debug_filter, handle) = reload::Layer::new(EnvFilter::new("off"));
    let debug_layer = fmt::layer()
        .with_ansi(false)
        .with_thread_ids(true)
        .with_thread_names(true)
        .with_writer(DebugWriter(Arc::clone(&debug_file)))
        .with_filter(debug_filter)
        .boxed();
    layers.push(debug_layer);
    if tracing_subscriber::registry()
        .with(layers)
        .try_init()
        .is_err()
    {
        return; // already set up (tests)
    }
    let _ = CONTROL.set(Control {
        debug_filter: handle,
        debug_file,
        applied: Mutex::new(None),
        gst_bridge: OnceLock::new(),
    });
    apply(debug);
}

/// Switch extended debug logging to `debug` (Settings → Debug, `config.set`).
pub fn apply(settings: &DebugConfig) {
    let Some(control) = CONTROL.get() else {
        return;
    };
    let gst_ready = gstreamer::INITIALIZED.load(Ordering::SeqCst);
    {
        let Ok(mut applied) = control.applied.lock() else {
            return;
        };
        // GStreamer's part waits for GStreamer: apply again once it is ready.
        let unchanged = applied.as_ref() == Some(settings)
            && (!settings.extended || control.gst_bridge.get().is_some() || !gst_ready);
        if unchanged {
            return;
        }
        *applied = Some(settings.clone());
    }
    let was = EXTENDED.load(Ordering::SeqCst);
    if settings.extended {
        if let Ok(mut file) = control.debug_file.lock() {
            if let Err(error) = file.open() {
                tracing::warn!(%error, path = %file.path.display(), "Could not open the debug log");
            }
        }
        let filter = EnvFilter::try_new(extended_filter(&settings.gst_log))
            .unwrap_or_else(|_| EnvFilter::new(extended_filter("warn")));
        let _ = control.debug_filter.reload(filter);
        EXTENDED.store(true, Ordering::SeqCst);
        if gst_ready {
            configure_gstreamer(control, Some(gst_threshold(&settings.gst_log)));
        }
        if !was {
            tracing::info!(
                path = %debug_log_path().display(),
                gst_log = %settings.gst_log,
                version = env!("CARGO_PKG_VERSION"),
                pid = std::process::id(),
                os = std::env::consts::OS,
                arch = std::env::consts::ARCH,
                supervised = crate::supervise::supervised(),
                "Extended debug logging is on"
            );
        }
    } else {
        if was {
            tracing::info!("Extended debug logging is off");
        }
        EXTENDED.store(false, Ordering::SeqCst);
        if gst_ready {
            configure_gstreamer(control, None);
        }
        let _ = control.debug_filter.reload(EnvFilter::new("off"));
        if let Ok(mut file) = control.debug_file.lock() {
            file.close();
        }
    }
}

/// The service log's filter when `RUST_LOG` is unset: this crate's own
/// target at info (it logs as `nw_backend::…`), `neurowatch` kept for
/// compatibility, the cloud's WebSocket control plane (`cloud_ws`), and
/// GStreamer's warnings while extended debug logging forwards them.
pub fn default_log_filter() -> String {
    "nw_backend=info,neurowatch=info,cloud_ws=info,gstreamer=warn".into()
}

/// The debug log's filter: other libraries' warnings, everything of ours,
/// GStreamer's messages down to `gst_level`.
pub fn extended_filter(gst_level: &str) -> String {
    format!(
        "warn,nw_backend=debug,neurowatch=debug,cloud_ws=debug,livekit=info,gstreamer={}",
        normalize_tracing_level(gst_level)
    )
}

/// `<state>/logs/backend-debug.log`, next to the service log: the state
/// directory is `$XDG_STATE_HOME/neurowatch` (`~/.local/state/neurowatch`)
/// on Linux, `%LOCALAPPDATA%\Neurowatch` on Windows, like the service
/// manager's (`ui/neurowatch/service/paths.py`).
pub fn debug_log_path() -> PathBuf {
    state_dir().join("logs").join("backend-debug.log")
}

/// `<state>/logs/service.log`: the service log's own file under systemd.
pub fn service_log_path() -> PathBuf {
    state_dir().join("logs").join("service.log")
}

pub(crate) fn state_dir() -> PathBuf {
    let non_empty = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        non_empty("LOCALAPPDATA")
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("Neurowatch")
    } else {
        non_empty("XDG_STATE_HOME")
            .or_else(|| dirs::home_dir().map(|home| home.join(".local").join("state")))
            .unwrap_or_else(std::env::temp_dir)
            .join("neurowatch")
    }
}

/// GStreamer's threshold for a `debug.gst_log` level.
pub fn gst_threshold(level: &str) -> gstreamer::DebugLevel {
    use gstreamer::DebugLevel;
    match normalize_tracing_level(level) {
        "error" => DebugLevel::Error,
        "info" => DebugLevel::Info,
        "debug" => DebugLevel::Debug,
        "trace" => DebugLevel::Log,
        _ => DebugLevel::Warning,
    }
}

/// Forward GStreamer's log to ours at `threshold`, or stop (`None`).
fn configure_gstreamer(control: &Control, threshold: Option<gstreamer::DebugLevel>) {
    let bridged = *control.gst_bridge.get_or_init(|| {
        if std::env::var_os("GST_DEBUG").is_some() {
            tracing::info!("GST_DEBUG is set: GStreamer's log stays as it asks");
            return false;
        }
        // Its default handler prints to standard error; ours goes through
        // the log's filters instead.
        gstreamer::log::remove_default_log_function();
        gstreamer::log::add_log_function(forward_gstreamer);
        true
    });
    if !bridged {
        return;
    }
    match threshold {
        Some(level) => {
            gstreamer::log::set_default_threshold(level);
            gstreamer::log::set_active(true);
        }
        None => {
            gstreamer::log::set_default_threshold(gstreamer::DebugLevel::None);
            gstreamer::log::set_active(false);
        }
    }
}

/// One GStreamer message, as a `gstreamer` log line. Runs on GStreamer's
/// threads, streaming ones included: it only formats and writes.
fn forward_gstreamer(
    category: gstreamer::DebugCategory,
    level: gstreamer::DebugLevel,
    file: &gstreamer::glib::GStr,
    function: &gstreamer::glib::GStr,
    line: u32,
    object: Option<&gstreamer::LoggedObject>,
    message: &gstreamer::DebugMessage,
) {
    use gstreamer::DebugLevel;
    if !extended() {
        return;
    }
    let Some(text) = message.get() else {
        return;
    };
    // GStreamer prints stream addresses (with their user and password),
    // headers and properties as it works: nothing secret reaches the log.
    // What reaches the service log (warnings and errors) is limited per
    // place in GStreamer's code; the debug log's own levels are not.
    let note = if matches!(
        level,
        DebugLevel::Error | DebugLevel::Warning | DebugLevel::Fixme
    ) {
        static REPEATS: OnceLock<Mutex<Repeats>> = OnceLock::new();
        let place = (file.as_ptr() as usize, line);
        let repeat = REPEATS
            .get_or_init(Mutex::default)
            .lock()
            .map(|mut repeats| repeats.line(place, std::time::Instant::now()))
            .unwrap_or(Repeat::Log);
        match repeat {
            Repeat::LeaveOut => return,
            Repeat::Log => String::new(),
            Repeat::LogAfter(count) => format!(" ({count} more like it were left out)"),
            Repeat::LogLast => format!(
                " (more like it are left out for {} s)",
                GST_REPEAT_WINDOW.as_secs()
            ),
        }
    } else {
        String::new()
    };
    let text = sanitize_gstreamer_text(&text);
    let text = format!("{text}{note}");
    let text = text.as_str();
    let category = category.name();
    let object = object.map(|object| object.to_string()).unwrap_or_default();
    let at = format_args!("{file}:{line} {function}");
    match level {
        DebugLevel::Error => {
            tracing::error!(target: "gstreamer", category, object = %object, at = %at, "{text}")
        }
        DebugLevel::Warning | DebugLevel::Fixme => {
            tracing::warn!(target: "gstreamer", category, object = %object, at = %at, "{text}")
        }
        DebugLevel::Info => {
            tracing::info!(target: "gstreamer", category, object = %object, at = %at, "{text}")
        }
        DebugLevel::Debug => {
            tracing::debug!(target: "gstreamer", category, object = %object, at = %at, "{text}")
        }
        _ => tracing::trace!(target: "gstreamer", category, object = %object, at = %at, "{text}"),
    }
}

/// `text` with credentials removed: the user and password of any address
/// (`scheme://user:password@host` becomes `scheme://host`), the value of an
/// `Authorization`-style header, and the value of `password=`-like fields.
pub(crate) fn sanitize_gstreamer_text(text: &str) -> std::borrow::Cow<'_, str> {
    let lower = text.to_ascii_lowercase();
    let has_userinfo = lower.contains("://");
    let has_marker = [
        "authorization",
        "password",
        "passwd",
        "pwd=",
        "secret",
        "token=",
        "apikey=",
        "auth=",
        "pass=",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if !has_userinfo && !has_marker {
        return std::borrow::Cow::Borrowed(text);
    }
    // `to_ascii_lowercase` keeps every byte offset, so `lower` indexes `text`.
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest_lower = &lower[at..];
        let url = rest_lower.find("://");
        let field = SECRET_FIELDS
            .iter()
            .filter_map(|field| {
                rest_lower
                    .match_indices(field)
                    .find(|(index, _)| {
                        // The new short field names are whole names. Keep the
                        // existing suffix matches for fields like access_token.
                        !matches!(*field, "apikey=" | "auth=" | "pass=")
                            || lower[..at + index]
                                .chars()
                                .next_back()
                                .is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
                    })
                    .map(|(index, _)| (index, field.len()))
            })
            .min();
        match (url, field) {
            (Some(scheme), field) if field.is_none_or(|(index, _)| scheme < index) => {
                let authority = at + scheme + 3;
                let end = text[authority..]
                    .find(|c: char| {
                        matches!(c, '/' | '?' | '#') || c.is_whitespace() || "\"'<>)]}".contains(c)
                    })
                    .map_or(text.len(), |index| authority + index);
                out.push_str(&text[at..authority]);
                let userinfo_end = text[authority..end].rfind('@').map(|i| authority + i + 1);
                out.push_str(&text[userinfo_end.unwrap_or(authority)..end]);
                at = end;
            }
            (_, Some((index, length))) => {
                let value_start = at + index + length;
                // A header's value runs to the end of its line; another
                // field's to the next space, quote, `&`, `;` or `,`.
                let whole_line = lower[at + index..value_start].contains("authorization");
                let value_end = text[value_start..]
                    .find(|c: char| {
                        if whole_line {
                            c == '\n' || c == '\r'
                        } else {
                            c.is_whitespace() || "&;,\"'".contains(c)
                        }
                    })
                    .map_or(text.len(), |i| value_start + i);
                out.push_str(&text[at..value_start]);
                out.push_str("<hidden>");
                at = value_end;
            }
            (_, None) => {
                out.push_str(&text[at..]);
                break;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Field openings whose value is secret; the value follows directly.
const SECRET_FIELDS: &[&str] = &[
    "authorization: ",
    "authorization=",
    "password=",
    "passwd=",
    "pwd=",
    "user-pw=",
    "token=",
    "apikey=",
    "auth=",
    "pass=",
    "\"password\":\"",
    "password:",
];

fn normalize_tracing_level(level: &str) -> &'static str {
    match level.trim().to_ascii_lowercase().as_str() {
        "warning" | "warn" => "warn",
        "err" | "error" => "error",
        "off" => "off",
        "info" => "info",
        "debug" => "debug",
        "trace" | "log" => "trace",
        "0" => "0",
        "1" => "1",
        "2" => "2",
        "3" => "3",
        "4" => "4",
        "5" => "5",
        _ => "warn",
    }
}

fn normalize_env_filter(filter: &str) -> String {
    filter
        .split(',')
        .map(|directive| {
            let Some((target, level)) = directive.rsplit_once('=') else {
                return directive.to_owned();
            };
            format!("{target}={}", normalize_tracing_level(level))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// A log file that rotates by size: `name`, `name.1` (newest) … up to
/// `files` files in all. Closed, it drops what it is given.
struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    files: usize,
    file: Option<File>,
    written: u64,
}

impl RotatingFile {
    fn new(path: PathBuf, max_bytes: u64, files: usize) -> Self {
        Self {
            path,
            max_bytes,
            files: files.max(1),
            file: None,
            written: 0,
        }
    }

    fn open(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            // Debug logs show camera addresses and timings: owner only, and a
            // log made loose by an earlier version is tightened.
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let log = options.open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = log.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        self.written = log.metadata().map(|m| m.len()).unwrap_or(0);
        if self.written > self.max_bytes.saturating_mul(2) {
            // From before this file had a limit (an earlier version appended
            // to it for ever): rotating it would keep gigabytes as `.1`.
            // Emptied through a handle of its own that may write: a handle
            // opened for appending may not shorten the file on Windows
            // (opened with append only, it cannot be shortened there).
            drop(log);
            let mut empty = OpenOptions::new();
            empty.write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                empty.custom_flags(libc::O_NOFOLLOW);
            }
            drop(empty.open(&self.path)?);
            self.written = 0;
            return self.open();
        }
        self.file = Some(log);
        Ok(())
    }

    fn close(&mut self) {
        self.file = None;
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            return Ok(());
        }
        if self.written > 0 && self.written + buf.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if let Some(file) = self.file.as_mut() {
            file.write_all(buf)?;
            self.written += buf.len() as u64;
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        if self.files > 1 {
            for index in (1..self.files).rev() {
                let from = numbered(&self.path, index - 1);
                if from.exists() {
                    let to = numbered(&self.path, index);
                    // Windows cannot rename onto an existing file.
                    let _ = std::fs::remove_file(&to);
                    std::fs::rename(&from, &to)?;
                }
            }
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
        self.written = 0;
        self.open()
    }
}

/// `path` itself for 0, else `path.<n>`.
fn numbered(path: &Path, n: usize) -> PathBuf {
    if n == 0 {
        return path.to_owned();
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

#[derive(Clone)]
struct DebugWriter(Arc<Mutex<RotatingFile>>);

impl Write for DebugWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut file) = self.0.lock() {
            // A log that cannot be written must not fail what is logged.
            let _ = file.write(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DebugWriter {
    type Writer = DebugWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// For tests that read what they log.
#[cfg(test)]
pub(crate) mod test_capture {
    use std::sync::OnceLock;

    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::{DefaultGuard, Interest};
    use tracing::{Dispatch, Event, Metadata, Subscriber};

    /// Sets `subscriber` as this thread's default, like
    /// [`tracing::subscriber::set_default`], and makes sure it sees every
    /// line logged on this thread while the guard lives.
    ///
    /// tracing caches, for the whole process, whether a log call site is
    /// wanted at all. While only one subscriber exists, a call site reached
    /// for the first time is asked about on whichever thread reaches it; a
    /// parallel test's thread has no subscriber, so the site is cached as
    /// never wanted, and its lines are then dropped even on the thread that
    /// captures them. A second subscriber that lives for the rest of the test
    /// run and leaves every call site to each thread's own subscriber keeps
    /// the cache from deciding ("sometimes"), whichever thread comes first.
    pub(crate) fn set_default<S>(subscriber: S) -> DefaultGuard
    where
        S: Subscriber + Send + Sync + 'static,
    {
        static UNDECIDED: OnceLock<Dispatch> = OnceLock::new();
        UNDECIDED.get_or_init(|| Dispatch::new(Undecided));
        tracing::subscriber::set_default(subscriber)
    }

    /// Logs nothing and never caches a decision.
    struct Undecided;

    impl Subscriber for Undecided {
        fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
            Interest::sometimes()
        }

        fn enabled(&self, _: &Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}

        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn event(&self, _: &Event<'_>) {}

        fn enter(&self, _: &Id) {}

        fn exit(&self, _: &Id) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (2026-11-26): under systemd the service log went only to the
    /// journal, which a Raspberry Pi kept for an hour: a recording failure
    /// overnight left nothing to read. It now has its own file there too.
    #[test]
    fn under_systemd_the_service_log_also_has_its_own_file() {
        assert!(service_file_wanted(Some(std::ffi::OsStr::new("8:12345"))));
        assert!(
            !service_file_wanted(None),
            "the service manager writes the file itself"
        );
        assert!(!service_file_wanted(Some(std::ffi::OsStr::new(""))));
        assert!(service_log_path().ends_with("logs/service.log"));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time after the epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "neurowatch-logging-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_service_without_a_service_manager_writes_its_log_to_its_own_file() {
        assert_eq!(own_service_log(None), None);
        assert_eq!(own_service_log(Some(std::ffi::OsStr::new(""))), None);
        assert_eq!(
            own_service_log(Some(std::ffi::OsStr::new("/state/logs/service.log"))),
            Some(PathBuf::from("/state/logs/service.log"))
        );
    }

    /// An oversized log from before the limit is emptied, not kept as a
    /// rotated copy.
    #[test]
    fn a_log_from_before_the_limit_is_emptied_not_kept() {
        let dir = temp_dir("oversize");
        let path = dir.join("service.log");
        std::fs::write(&path, vec![b'x'; 5000]).unwrap();
        let mut log = RotatingFile::new(path.clone(), 1000, 3);
        log.open().unwrap();
        log.write(b"first line\n").unwrap();
        log.close();
        assert_eq!(std::fs::read(&path).unwrap(), b"first line\n");
        assert!(!numbered(&path, 1).exists(), "nothing oversized is kept");
        // A file within twice the limit is rotated as usual.
        std::fs::write(&path, vec![b'y'; 1500]).unwrap();
        let mut log = RotatingFile::new(path.clone(), 1000, 3);
        log.open().unwrap();
        log.write(b"next\n").unwrap();
        assert_eq!(std::fs::read(numbered(&path, 1)).unwrap().len(), 1500);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A camera whose stream the parser cannot follow can make it warn for
    /// every picture: the service log keeps a few lines and a count.
    #[test]
    fn a_repeating_gstreamer_message_is_limited_and_counted() {
        let start = std::time::Instant::now();
        let mut repeats = Repeats::default();
        let place = (0x1000, 1097);
        let mut logged = Vec::new();
        // 25 a second for 30 s.
        for index in 0..750u32 {
            let now = start + std::time::Duration::from_millis(u64::from(index) * 40);
            match repeats.line(place, now) {
                Repeat::LeaveOut => {}
                other => logged.push((index / 25, other)),
            }
        }
        assert_eq!(
            logged,
            vec![
                (0, Repeat::Log),
                (0, Repeat::Log),
                (0, Repeat::Log),
                (0, Repeat::Log),
                (0, Repeat::LogLast),
                (10, Repeat::LogAfter(245)),
                (10, Repeat::Log),
                (10, Repeat::Log),
                (10, Repeat::Log),
                (10, Repeat::LogLast),
                (20, Repeat::LogAfter(245)),
                (20, Repeat::Log),
                (20, Repeat::Log),
                (20, Repeat::Log),
                (20, Repeat::LogLast),
            ],
            "15 lines instead of 750"
        );
        // Another place in the code is counted on its own.
        assert_eq!(repeats.line((0x1000, 2167), start), Repeat::Log);
    }

    #[test]
    fn default_log_filter_enables_this_crates_own_log_target() {
        // Events are emitted under the crate target `nw_backend::…`; a filter
        // that only names `neurowatch` silently drops every backend log line.
        let filter = default_log_filter();
        assert!(
            filter.split(',').any(|d| d == "nw_backend=info"),
            "{filter}"
        );
        assert!(EnvFilter::try_new(&filter).is_ok());
    }

    #[test]
    fn the_extended_filter_logs_ours_at_debug_and_gstreamer_at_its_level() {
        let filter = extended_filter("warning");
        assert!(filter.contains("nw_backend=debug") && filter.contains("gstreamer=warn"));
        assert!(extended_filter("debug").contains("gstreamer=debug"));
        assert!(extended_filter("nonsense").contains("gstreamer=warn"));
        assert!(EnvFilter::try_new(extended_filter("info")).is_ok());
    }

    #[test]
    fn gstreamer_levels_follow_the_setting() {
        use gstreamer::DebugLevel;
        assert_eq!(gst_threshold("warning"), DebugLevel::Warning);
        assert_eq!(gst_threshold("error"), DebugLevel::Error);
        assert_eq!(gst_threshold("debug"), DebugLevel::Debug);
        assert_eq!(gst_threshold("?"), DebugLevel::Warning);
    }

    #[test]
    fn gstreamer_messages_lose_credentials_before_they_are_logged() {
        let cases = [
            (
                "Connecting to rtsp://admin:hunter2@192.0.2.5:554/live?x=1 now",
                "Connecting to rtsp://192.0.2.5:554/live?x=1 now",
            ),
            (
                "url rtsp://u:p@ss@cam.example/s and http://a:b@h/",
                "url rtsp://cam.example/s and http://h/",
            ),
            (
                ">Authorization: Digest username=\"a\", response=\"abc\"\r\nCSeq: 3",
                ">Authorization: <hidden>\r\nCSeq: 3",
            ),
            (
                "set user-id=admin password=hunter2 ok",
                "set user-id=admin password=<hidden> ok",
            ),
            (
                "no secrets, only ünïcode and rtsp://cam/x",
                "no secrets, only ünïcode and rtsp://cam/x",
            ),
        ];
        for (input, expected) in cases {
            let shown = sanitize_gstreamer_text(input);
            assert_eq!(shown, expected, "{input}");
            assert!(
                !shown.contains("hunter2") && !shown.contains("u:p"),
                "{shown}"
            );
        }
        assert!(matches!(
            sanitize_gstreamer_text("plain line"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn gstreamer_messages_hide_new_credential_fields_but_keep_unrelated_names() {
        for (input, expected) in [
            ("APIKEY=key", "APIKEY=<hidden>"),
            ("Auth=secret", "Auth=<hidden>"),
            ("Pass=pw", "Pass=<hidden>"),
            ("bypass=1 passport=2 author=3 myapikey=4", "bypass=1 passport=2 author=3 myapikey=4"),
            ("bypass=1 preauth=2 x-pass=3 pass=real", "bypass=1 preauth=2 x-pass=3 pass=<hidden>"),
            ("rtsp://cam/live?channel=1;apiKey=k&auth=a;pass=p&access_token=t", "rtsp://cam/live?channel=1;apiKey=<hidden>&auth=<hidden>;pass=<hidden>&access_token=<hidden>"),
            ("password=p passwd=q pwd=r token=t", "password=<hidden> passwd=<hidden> pwd=<hidden> token=<hidden>"),
        ] {
            assert_eq!(sanitize_gstreamer_text(input), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_debug_log_is_made_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("log-mode");
        let path = dir.join("backend-debug.log");
        std::fs::write(&path, b"old line\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut log = RotatingFile::new(path.clone(), 1000, 2);
        log.open().unwrap();
        log.write(b"new line\n").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Rotation makes a new file: also private.
        log.rotate().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rust_log_levels_are_normalized() {
        assert_eq!(
            normalize_env_filter("nw_backend=warning,x=err"),
            "nw_backend=warn,x=error"
        );
    }

    #[test]
    fn the_debug_log_rotates_by_size_and_keeps_a_few_files() {
        let dir = temp_dir("rotate");
        let path = dir.join("backend-debug.log");
        let mut log = RotatingFile::new(path.clone(), 10, 3);
        log.write(b"dropped while closed\n").expect("write");
        assert!(!path.exists(), "closed: nothing written");

        log.open().expect("open");
        for line in ["aaaaaaaa\n", "bbbbbbbb\n", "cccccccc\n", "dddddddd\n"] {
            log.write(line.as_bytes()).expect("write");
        }
        let read = |p: &Path| std::fs::read_to_string(p).expect("read");
        assert_eq!(read(&path), "dddddddd\n");
        assert_eq!(read(&numbered(&path, 1)), "cccccccc\n");
        assert_eq!(read(&numbered(&path, 2)), "bbbbbbbb\n");
        assert!(!numbered(&path, 3).exists(), "at most three files");

        // Reopened, it continues the current file and its size.
        log.close();
        log.open().expect("reopen");
        log.write(b"e\n").expect("write");
        assert_eq!(read(&path), "e\n", "full: rotated first");
        assert_eq!(read(&numbered(&path, 1)), "dddddddd\n");
        assert_eq!(read(&numbered(&path, 2)), "cccccccc\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_debug_log_lives_with_the_service_log() {
        let path = debug_log_path();
        assert!(path.ends_with(Path::new("logs").join("backend-debug.log")));
        let state = path.parent().and_then(Path::parent).expect("state dir");
        let name = state.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert!(
            name.eq_ignore_ascii_case("neurowatch"),
            "{}",
            path.display()
        );
    }

    #[test]
    fn tracing_levels_and_env_filters_are_normalized_for_every_spelling() {
        for (given, wanted) in [
            ("Warning", "warn"),
            ("ERR", "error"),
            (" off ", "off"),
            ("info", "info"),
            ("debug", "debug"),
            ("log", "trace"),
            ("trace", "trace"),
            ("0", "0"),
            ("1", "1"),
            ("2", "2"),
            ("3", "3"),
            ("4", "4"),
            ("5", "5"),
            ("unknown", "warn"),
        ] {
            assert_eq!(normalize_tracing_level(given), wanted, "{given}");
        }
        assert_eq!(normalize_env_filter("info"), "info");
        assert_eq!(normalize_env_filter("a=err,b=log,c"), "a=error,b=trace,c");
        for (given, level) in [
            ("info", gstreamer::DebugLevel::Info),
            ("trace", gstreamer::DebugLevel::Log),
            ("log", gstreamer::DebugLevel::Log),
        ] {
            assert_eq!(gst_threshold(given), level);
        }
    }

    #[test]
    fn a_single_file_log_replaces_itself_and_numbered_names_append_the_index() {
        let dir = temp_dir("single");
        let path = dir.join("x.log");
        assert_eq!(numbered(&path, 0), path);
        assert_eq!(numbered(&path, 2), dir.join("x.log.2"));
        let mut log = RotatingFile::new(path.clone(), 8, 0);
        assert_eq!(log.files, 1, "at least one file is kept");
        log.open().expect("open");
        log.open().expect("opening twice is harmless");
        log.write(b"1234567\n").expect("write");
        log.write(b"abc\n").expect("write rotates");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "abc\n");
        assert!(!numbered(&path, 1).exists());

        // The writer never fails what is logged, even with the file gone.
        let shared = Arc::new(Mutex::new(log));
        let mut writer = DebugWriter(Arc::clone(&shared));
        assert_eq!(writer.write(b"more\n").expect("write"), 5);
        writer.flush().expect("flush");
        let _ = writer.make_writer();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(writer.write(b"lost").expect("write"), 4);
    }

    #[test]
    fn a_log_that_cannot_be_opened_reports_it() {
        let dir = temp_dir("blocked");
        let blocker = dir.join("file");
        std::fs::write(&blocker, b"x").expect("write");
        let mut log = RotatingFile::new(blocker.join("logs").join("x.log"), 10, 2);
        assert!(log.open().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The only test that sets up the process-wide log (it can be set once).
    #[test]
    fn extended_debug_logging_switches_on_and_off_at_once() {
        let dir = temp_dir("init");
        std::env::set_var("XDG_STATE_HOME", &dir);
        std::env::set_var("RUST_LOG", "nw_backend=warning");
        init(&DebugConfig::default());
        std::env::remove_var("RUST_LOG");
        if CONTROL.get().is_none() {
            // Another test installed a subscriber first: nothing to switch.
            return;
        }
        assert!(!extended());
        let path = debug_log_path();
        assert!(path.starts_with(&dir));
        let read = || std::fs::read_to_string(&path).unwrap_or_default();

        let on = DebugConfig {
            gst_log: "warn".into(),
            extended: true,
        };
        apply(&on);
        assert!(extended());
        tracing::debug!("debug line while extended");
        assert!(
            read().contains("Extended debug logging is on"),
            "{}",
            read()
        );
        assert!(read().contains("debug line while extended"));
        apply(&on); // a repeat does nothing

        // GStreamer's messages join the log once GStreamer is up.
        gstreamer::init().expect("gstreamer");
        let category = gstreamer::DebugCategory::new(
            "nw-logging-test",
            gstreamer::DebugColorFlags::empty(),
            Some("logging test"),
        );
        let verbose = DebugConfig {
            gst_log: "trace".into(),
            extended: true,
        };
        apply(&verbose);
        if std::env::var_os("GST_DEBUG").is_none() {
            gstreamer::error!(category, "gst error line");
            gstreamer::warning!(category, "gst warning line");
            gstreamer::fixme!(category, "gst fixme line");
            gstreamer::info!(category, "gst info line");
            gstreamer::debug!(category, "gst debug line");
            gstreamer::log!(category, "gst log line");
            let text = read();
            for line in ["gst error line", "gst warning line", "gst fixme line"] {
                assert!(text.contains(line), "{line} missing from {text}");
            }
            for line in ["gst info line", "gst debug line", "gst log line"] {
                assert!(text.contains(line), "{line} missing from {text}");
            }
        }
        // An unusable level falls back to warnings.
        apply(&DebugConfig {
            gst_log: "nonsense".into(),
            extended: true,
        });

        apply(&DebugConfig::default());
        assert!(!extended());
        let before = read();
        tracing::debug!("debug line after switching off");
        assert_eq!(read(), before, "closed: nothing more is written");
        apply(&DebugConfig::default()); // repeat while off
        assert!(read().contains("Extended debug logging is off"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Regression (2026-12-19): a test capturing its log lost lines whose call
    /// site a parallel test, on a thread without a subscriber, reached first;
    /// tracing had cached the site as never wanted.
    #[test]
    fn a_captured_log_keeps_lines_another_thread_without_a_subscriber_reached_first() {
        fn log_line() {
            tracing::debug!(target: "nw_backend::logging::capture", "reached on both threads");
        }
        let output = Captured::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_env_filter("nw_backend=debug")
            .with_writer(move || writer.clone())
            .finish();
        let _guard = test_capture::set_default(subscriber);
        std::thread::spawn(log_line).join().unwrap();
        log_line();
        let logs = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("reached on both threads"), "{logs:?}");
    }
}
