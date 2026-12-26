//! The recorder's local time zone: the time zone setting (`AppConfig::timezone`)
//! when one is chosen, else the system's. Every local time the backend makes
//! (recording day folders, recording schedules, alert rule hours, the archive
//! window, alert texts, export file names, watermarks) is read through here.
//!
//! With no setting, the system zone is read exactly as before: through the C
//! library's `localtime_r` on Unix (so the system zone, `TZ` and POSIX `TZ`
//! rules all keep working) and through Windows' own clock on Windows.
//! `time`'s own `UtcOffset::local_offset_at` and `OffsetDateTime::now_local`
//! refuse to answer on Unix once a process has more than one thread (which
//! the backend always has): they fail, and callers fell back to UTC, so a
//! recording folder could be named by the UTC date at one moment and the
//! local date at another (2026-11-26). `localtime_r` is thread-safe.
//!
//! A chosen zone is an IANA name ("Asia/Tokyo") whose rules come from the
//! copy of the time zone database built into the binary (`jiff`), so it
//! behaves the same on Windows and in containers without zone data. It is
//! held in one process-wide value, swapped when the setting changes: a change
//! applies to the next local time read, with no restart. The process `TZ` is
//! never changed (`tzset` is not safe while other threads read the time).

use std::sync::{OnceLock, PoisonError, RwLock};

use jiff::tz::{TimeZone, TimeZoneDatabase};
use serde::Serialize;
use time::{OffsetDateTime, UtcOffset};

/// The longest time zone name the setting takes.
pub const MAX_ZONE_NAME_LEN: usize = 64;

/// Why a time zone setting was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ZoneError {
    #[error("the time zone is blank; leave it empty for the system time zone")]
    Blank,
    #[error("the time zone name is longer than {MAX_ZONE_NAME_LEN} characters")]
    TooLong,
    #[error(
        "\"{0}\" is a UTC offset, not a time zone; choose a time zone by its name, such as Asia/Tokyo"
    )]
    Offset(String),
    #[error(
        "\"{0}\" is a POSIX TZ rule, not a time zone name; choose a time zone by its name, such as America/New_York"
    )]
    PosixRule(String),
    #[error("\"{0}\" is not a known time zone; use a name such as Asia/Tokyo or Europe/Berlin")]
    Unknown(String),
}

/// Where the effective time zone comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ZoneSource {
    /// The recorder's time zone setting.
    Setting,
    /// The operating system's zone (`/etc/localtime`, Windows' zone).
    System,
    /// The `TZ` environment variable (a container's usual way).
    Tz,
    /// Nothing sets a zone: the C library uses UTC.
    Utc,
}

/// The time zone local times follow now, for clients to show and convert
/// with (`config.get`, `system.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectiveZone {
    /// The IANA name, when one is known (`null` for a POSIX `TZ` rule, or a
    /// system zone that cannot be named).
    pub name: Option<String>,
    pub source: ZoneSource,
    /// The offset from UTC now, in minutes (east positive).
    pub utc_offset_minutes: i32,
    /// The zone's abbreviation now ("JST", "EDT", "+1030").
    pub abbreviation: String,
}

/// A chosen zone: its canonical name and its rules.
#[derive(Clone, Debug)]
struct Chosen {
    name: String,
    zone: TimeZone,
}

/// The zone local times are read in.
#[derive(Clone, Debug)]
enum Zone {
    /// The system's, through the C library or Windows.
    System,
    Chosen(Chosen),
}

/// The time zone setting in force (`None`: the system zone). Readers clone
/// the rules (a reference count) and never hold the lock while computing.
static CHOSEN: RwLock<Option<Chosen>> = RwLock::new(None);

fn database() -> &'static TimeZoneDatabase {
    static DATABASE: OnceLock<TimeZoneDatabase> = OnceLock::new();
    DATABASE.get_or_init(TimeZoneDatabase::bundled)
}

fn current() -> Zone {
    CHOSEN
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .map_or(Zone::System, Zone::Chosen)
}

/// `name` checked as a time zone setting: `Ok(None)` for `""` (the system
/// zone), else its canonical IANA name ("asia/tokyo" gives "Asia/Tokyo").
/// Surrounding spaces are trimmed. Refused: a blank name, names over
/// [`MAX_ZONE_NAME_LEN`] characters, UTC offsets ("+09:00", "UTC+9"), POSIX
/// `TZ` rules ("EST5EDT", "JST-9") and names the time zone database does not
/// know.
pub fn validate(name: &str) -> Result<Option<String>, ZoneError> {
    Ok(resolve(name)?.map(|chosen| chosen.name))
}

fn resolve(raw: &str) -> Result<Option<Chosen>, ZoneError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let name = raw.trim();
    if name.is_empty() {
        return Err(ZoneError::Blank);
    }
    if name.chars().count() > MAX_ZONE_NAME_LEN {
        return Err(ZoneError::TooLong);
    }
    if is_offset(name) {
        return Err(ZoneError::Offset(name.to_owned()));
    }
    // A name without an area ("UTC", "Japan") never holds a digit: those
    // are POSIX rules ("EST5EDT", "CST6CDT", "JST-9"), even where the
    // database keeps a legacy zone by that name. Transition dates (",M3.2.0/2")
    // and quoted abbreviations ("<+09>-9") are POSIX rules too.
    let posix_syntax = name.chars().any(|c| matches!(c, ',' | '<' | '>'));
    if posix_syntax || (!name.contains('/') && name.chars().any(|c| c.is_ascii_digit())) {
        return Err(ZoneError::PosixRule(name.to_owned()));
    }
    let unknown = || ZoneError::Unknown(name.to_owned());
    if !crate::cloud::link::is_timezone_name(name) {
        return Err(unknown());
    }
    let zone = database().get(name).map_err(|_| unknown())?;
    // `Etc/Unknown` resolves, but to no zone at all.
    let canonical = zone.iana_name().ok_or_else(unknown)?.to_owned();
    Ok(Some(Chosen {
        name: canonical,
        zone,
    }))
}

/// "+09:00", "-0330", "UTC+9", "GMT-05:00": a UTC offset written as a zone.
fn is_offset(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let rest = ["UTC", "GMT", "UT"]
        .iter()
        .find_map(|prefix| upper.strip_prefix(prefix))
        .unwrap_or(&upper);
    let Some(digits) = rest.strip_prefix(['+', '-']) else {
        return false;
    };
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit() || c == ':')
}

/// Use the time zone setting `setting` from now on (`None` or `""`: the
/// system zone). Checked like [`validate`]; a refused name changes nothing.
/// Returns the canonical name in force.
pub fn set_zone(setting: Option<&str>) -> Result<Option<String>, ZoneError> {
    let chosen = match setting {
        Some(name) => resolve(name)?,
        None => None,
    };
    let name = chosen.as_ref().map(|chosen| chosen.name.clone());
    let mut slot = CHOSEN.write().unwrap_or_else(PoisonError::into_inner);
    let before = slot.as_ref().map(|chosen| chosen.name.clone());
    *slot = chosen;
    drop(slot);
    if before != name {
        tracing::info!(
            timezone = name.as_deref().unwrap_or("system default"),
            "Recorder time zone set"
        );
    }
    Ok(name)
}

/// The time zone setting in force (`None`: the system zone).
pub fn zone_setting() -> Option<String> {
    CHOSEN
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|chosen| chosen.name.clone())
}

/// The recorder's offset from UTC at `at` (None: it cannot be read).
pub fn offset_at(at: OffsetDateTime) -> Option<UtcOffset> {
    offset_in(&current(), at)
}

fn offset_in(zone: &Zone, at: OffsetDateTime) -> Option<UtcOffset> {
    match zone {
        Zone::System => system_offset_at(at),
        Zone::Chosen(chosen) => chosen_offset_at(&chosen.zone, at),
    }
}

fn chosen_offset_at(zone: &TimeZone, at: OffsetDateTime) -> Option<UtcOffset> {
    let instant = jiff::Timestamp::from_second(at.unix_timestamp()).ok()?;
    UtcOffset::from_whole_seconds(zone.to_offset(instant).seconds()).ok()
}

/// The system zone's offset at `at`.
fn system_offset_at(at: OffsetDateTime) -> Option<UtcOffset> {
    #[cfg(unix)]
    {
        let calendar = system_tm(at.unix_timestamp())?;
        UtcOffset::from_whole_seconds(i32::try_from(calendar.tm_gmtoff).ok()?).ok()
    }
    #[cfg(not(unix))]
    {
        UtcOffset::local_offset_at(at).ok()
    }
}

/// `localtime_r` for `seconds` since the epoch.
#[cfg(unix)]
fn system_tm(seconds: i64) -> Option<libc::tm> {
    // time_t is 32-bit on some supported Unix targets.
    #[allow(clippy::useless_conversion)]
    let seconds: libc::time_t = seconds.try_into().ok()?;
    let mut calendar = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: `localtime_r` is the thread-safe variant; it fills `tm`
    // completely when it returns non-null, and only then is it read.
    unsafe {
        if libc::localtime_r(&seconds, calendar.as_mut_ptr()).is_null() {
            return None;
        }
        Some(calendar.assume_init())
    }
}

/// `at` in the recorder's time zone (UTC when that cannot be read).
pub fn local(at: OffsetDateTime) -> OffsetDateTime {
    offset_at(at).map_or(at, |offset| at.to_offset(offset))
}

/// The recorder's local date of `at` as `YYYY-MM-DD`: a recording folder's
/// name.
pub fn date_stamp(at: OffsetDateTime) -> String {
    stamp(local(at))
}

/// The instant the recorder's local calendar day `date` starts: its local
/// midnight, or where a DST change skips midnight, the first local minute
/// the day has. `None` when the zone cannot be read. Read through the same
/// zone as every other local time (the setting, else the system zone).
pub fn start_of_day(date: time::Date) -> Option<OffsetDateTime> {
    start_of_day_with(date, offset_at)
}

/// [`start_of_day`] with the offset read by `offset`.
fn start_of_day_with(
    date: time::Date,
    offset: impl Fn(OffsetDateTime) -> Option<UtcOffset>,
) -> Option<OffsetDateTime> {
    let local_date = |at: OffsetDateTime| offset(at).map(|o| at.to_offset(o).date());
    // Midnight read as if it were UTC, then moved by the zone's offset; a
    // second pass settles an offset that differs on the two sides of it.
    let naive = date.midnight().assume_utc();
    let shift = |at: OffsetDateTime| -> Option<OffsetDateTime> {
        Some(naive - time::Duration::seconds(i64::from(offset(at)?.whole_seconds())))
    };
    let first = shift(naive)?;
    let second = shift(first)?;
    let mut start = [first, second]
        .into_iter()
        .filter(|at| local_date(*at) == Some(date))
        .min()
        // Midnight skipped and both guesses landed the evening before: the
        // day starts an hour (at most two) later.
        .or_else(|| {
            (1..=120)
                .map(|minutes| first.max(second) + time::Duration::minutes(minutes))
                .find(|at| local_date(*at) == Some(date))
        })?;
    // A repeated hour at midnight: the day started at its first occurrence.
    for _ in 0..120 {
        let earlier = start - time::Duration::minutes(1);
        if local_date(earlier) != Some(date) {
            break;
        }
        start = earlier;
    }
    Some(start)
}

fn stamp(local: OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        local.year(),
        u8::from(local.month()),
        local.day()
    )
}

/// The weekday (Monday = 0) and minute of the day of a local time.
fn calendar_of(local: OffsetDateTime) -> (u8, usize) {
    (
        local.weekday().number_days_from_monday(),
        usize::from(local.hour()) * 60 + usize::from(local.minute()),
    )
}

/// The recorder's local weekday (Monday = 0) and minute of the day at
/// `unix_s` seconds since the epoch: what recording schedules, alert rule
/// hours and the archive window compare against.
pub fn calendar_at(unix_s: i64) -> Option<(u8, usize)> {
    calendar_in(&current(), unix_s)
}

fn calendar_in(zone: &Zone, unix_s: i64) -> Option<(u8, usize)> {
    match zone {
        Zone::Chosen(chosen) => {
            let at = OffsetDateTime::from_unix_timestamp(unix_s).ok()?;
            Some(calendar_of(
                at.to_offset(chosen_offset_at(&chosen.zone, at)?),
            ))
        }
        Zone::System => system_calendar_at(unix_s),
    }
}

#[cfg(unix)]
fn system_calendar_at(unix_s: i64) -> Option<(u8, usize)> {
    let calendar = system_tm(unix_s)?;
    Some((
        u8::try_from((calendar.tm_wday + 6) % 7).ok()?,
        usize::try_from(calendar.tm_hour * 60 + calendar.tm_min).ok()?,
    ))
}

#[cfg(not(unix))]
fn system_calendar_at(unix_s: i64) -> Option<(u8, usize)> {
    let at = OffsetDateTime::from_unix_timestamp(unix_s).ok()?;
    Some(calendar_of(at.to_offset(system_offset_at(at)?)))
}

/// The recorder's local weekday and minute of the day now (see
/// [`calendar_at`]), read again on every call so DST changes and a changed
/// setting follow at once.
pub fn calendar_now() -> Option<(u8, usize)> {
    match current() {
        zone @ Zone::Chosen(_) => calendar_in(&zone, OffsetDateTime::now_utc().unix_timestamp()),
        Zone::System => system_calendar_now(),
    }
}

#[cfg(unix)]
fn system_calendar_now() -> Option<(u8, usize)> {
    system_calendar_at(OffsetDateTime::now_utc().unix_timestamp())
}

#[cfg(windows)]
fn system_calendar_now() -> Option<(u8, usize)> {
    let mut calendar =
        std::mem::MaybeUninit::<windows_sys::Win32::Foundation::SYSTEMTIME>::uninit();
    // SAFETY: GetLocalTime fills the supplied SYSTEMTIME.
    unsafe {
        windows_sys::Win32::System::SystemInformation::GetLocalTime(calendar.as_mut_ptr());
    }
    // SAFETY: filled above.
    let calendar = unsafe { calendar.assume_init() };
    Some((
        ((calendar.wDayOfWeek + 6) % 7) as u8,
        usize::from(calendar.wHour) * 60 + usize::from(calendar.wMinute),
    ))
}

#[cfg(not(any(unix, windows)))]
fn system_calendar_now() -> Option<(u8, usize)> {
    None
}

/// The time zone local times follow now: the setting, else the system zone
/// as the C library reads it (`TZ` when set, else the system's zone), else
/// UTC.
pub fn effective() -> EffectiveZone {
    effective_at(OffsetDateTime::now_utc())
}

/// [`effective`] at `at`.
pub fn effective_at(at: OffsetDateTime) -> EffectiveZone {
    effective_in(&current(), at)
}

fn effective_in(zone: &Zone, at: OffsetDateTime) -> EffectiveZone {
    effective_with(zone, at, system_zone_name)
}

/// [`effective_in`], the system zone named by `system_name` (given the
/// system offset) instead of the process environment and the OS.
fn effective_with(
    zone: &Zone,
    at: OffsetDateTime,
    system_name: impl FnOnce(UtcOffset) -> (Option<String>, ZoneSource),
) -> EffectiveZone {
    match zone {
        Zone::Chosen(chosen) => {
            let offset = chosen_offset_at(&chosen.zone, at).unwrap_or(UtcOffset::UTC);
            let abbreviation = jiff::Timestamp::from_second(at.unix_timestamp())
                .ok()
                .map(|instant| {
                    chosen
                        .zone
                        .to_offset_info(instant)
                        .abbreviation()
                        .to_owned()
                })
                .unwrap_or_else(|| numeric_abbreviation(offset));
            EffectiveZone {
                name: Some(chosen.name.clone()),
                source: ZoneSource::Setting,
                utc_offset_minutes: i32::from(offset.whole_minutes()),
                abbreviation,
            }
        }
        Zone::System => {
            let offset = system_offset_at(at).unwrap_or(UtcOffset::UTC);
            let (name, source) = system_name(offset);
            let abbreviation = system_abbreviation(at, name.as_deref(), offset);
            EffectiveZone {
                name,
                source,
                utc_offset_minutes: i32::from(offset.whole_minutes()),
                abbreviation,
            }
        }
    }
}

/// The canonical name of `name` when it is an IANA name the database knows.
fn known_name(name: &str) -> Option<String> {
    if !crate::cloud::link::is_timezone_name(name) {
        return None;
    }
    database().get(name).ok()?.iana_name().map(str::to_owned)
}

/// The system zone's name and where it comes from. The C library reads
/// `TZ` before the system's zone, so a set `TZ` is what local times follow.
fn system_zone_name(offset: UtcOffset) -> (Option<String>, ZoneSource) {
    #[cfg(unix)]
    let tz = std::env::var_os("TZ").map(|tz| tz.to_string_lossy().into_owned());
    // Windows' clock follows Windows' zone, never `TZ`.
    #[cfg(not(unix))]
    let tz: Option<String> = None;
    named_system_zone(tz.as_deref(), crate::cloud::link::system_timezone, offset)
}

/// [`system_zone_name`] from a `TZ` value (`tz`, Unix only) and the
/// system's own zone (`system`, read only when `TZ` is not set).
fn named_system_zone(
    tz: Option<&str>,
    system: impl FnOnce() -> Option<String>,
    offset: UtcOffset,
) -> (Option<String>, ZoneSource) {
    #[cfg(unix)]
    if let Some(tz) = tz {
        return tz_zone_name(tz, offset);
    }
    #[cfg(not(unix))]
    let _ = tz;
    match system() {
        Some(name) => (known_name(&name).or(Some(name)), ZoneSource::System),
        None => utc_fallback(offset),
    }
}

/// [`effective_at`] with the system zone read from a `TZ` value (`tz`) and
/// the system's own zone (`system`) instead of the process environment and
/// the OS. The setting in force and the system offset are the real ones.
#[cfg(test)]
pub(crate) fn effective_at_with(
    at: OffsetDateTime,
    tz: Option<&str>,
    system: Option<&str>,
) -> EffectiveZone {
    effective_with(&current(), at, |offset| {
        named_system_zone(tz, || system.map(str::to_owned), offset)
    })
}

/// The zone a `TZ` value names: an IANA name (`Asia/Tokyo`, `:Asia/Tokyo`,
/// a path under the zone folder), or no name for a POSIX rule; empty means
/// UTC to the C library.
#[cfg(unix)]
fn tz_zone_name(value: &str, offset: UtcOffset) -> (Option<String>, ZoneSource) {
    let value = value.strip_prefix(':').unwrap_or(value);
    if value.is_empty() {
        return utc_fallback(offset);
    }
    let value = [
        "/usr/share/zoneinfo/",
        "/usr/lib/zoneinfo/",
        "/etc/zoneinfo/",
    ]
    .iter()
    .find_map(|folder| value.strip_prefix(folder))
    .unwrap_or(value);
    (known_name(value), ZoneSource::Tz)
}

/// No zone is set: the C library uses UTC. Named only when the offset
/// agrees.
fn utc_fallback(offset: UtcOffset) -> (Option<String>, ZoneSource) {
    (offset.is_utc().then(|| "UTC".to_owned()), ZoneSource::Utc)
}

/// The system zone's abbreviation at `at`: the C library's, else the named
/// zone's when it agrees with the system offset, else the offset in the
/// database's style ("+09", "-0330").
fn system_abbreviation(at: OffsetDateTime, name: Option<&str>, offset: UtcOffset) -> String {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    if let Some(calendar) = system_tm(at.unix_timestamp()) {
        if !calendar.tm_zone.is_null() {
            // SAFETY: a non-null `tm_zone` set by `localtime_r` points to a
            // NUL-terminated string the C library keeps; copied at once.
            let abbreviation = unsafe { std::ffi::CStr::from_ptr(calendar.tm_zone) }
                .to_string_lossy()
                .into_owned();
            if !abbreviation.is_empty() {
                return abbreviation;
            }
        }
    }
    let named = name
        .and_then(|name| database().get(name).ok())
        .and_then(|zone| {
            let instant = jiff::Timestamp::from_second(at.unix_timestamp()).ok()?;
            let info = zone.to_offset_info(instant);
            (info.offset().seconds() == offset.whole_seconds())
                .then(|| info.abbreviation().to_owned())
        });
    named.unwrap_or_else(|| numeric_abbreviation(offset))
}

/// "+09", "-03", "+0530", "+0545": an offset written as the time zone
/// database writes zones without a letter abbreviation.
fn numeric_abbreviation(offset: UtcOffset) -> String {
    let sign = if offset.is_negative() { '-' } else { '+' };
    let hours = offset.whole_hours().unsigned_abs();
    let minutes = offset.minutes_past_hour().unsigned_abs();
    if minutes == 0 {
        format!("{sign}{hours:02}")
    } else {
        format!("{sign}{hours:02}{minutes:02}")
    }
}

/// Serialization of tests that change the process-wide time zone setting.
///
/// A test that sets the zone holds [`change`]/[`change_blocking`] (which put
/// the system zone back when dropped, even when the test fails); a test that
/// compares two readings of "now" in local time holds
/// [`steady`]/[`steady_blocking`] so no change lands between them.
#[cfg(test)]
pub(crate) mod testing {
    use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static ZONE_TESTS: RwLock<()> = RwLock::const_new(());

    /// Held while a test changes the zone; puts the system zone back on drop.
    pub(crate) struct ZoneChange {
        _guard: RwLockWriteGuard<'static, ()>,
    }

    impl Drop for ZoneChange {
        fn drop(&mut self) {
            let _ = super::set_zone(None);
        }
    }

    fn started(guard: RwLockWriteGuard<'static, ()>) -> ZoneChange {
        let _ = super::set_zone(None);
        ZoneChange { _guard: guard }
    }

    pub(crate) async fn change() -> ZoneChange {
        started(ZONE_TESTS.write().await)
    }

    pub(crate) fn change_blocking() -> ZoneChange {
        started(ZONE_TESTS.blocking_write())
    }

    pub(crate) async fn steady() -> RwLockReadGuard<'static, ()> {
        ZONE_TESTS.read().await
    }

    pub(crate) fn steady_blocking() -> RwLockReadGuard<'static, ()> {
        ZONE_TESTS.blocking_read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::format_description::well_known::Rfc3339;

    fn utc(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).expect("RFC 3339 time")
    }

    fn zone(name: &str) -> Zone {
        Zone::Chosen(
            resolve(name)
                .expect("a valid zone")
                .expect("a zone, not the system"),
        )
    }

    fn minutes(zone: &Zone, at: &str) -> i32 {
        i32::from(offset_in(zone, utc(at)).expect("offset").whole_minutes())
    }

    fn stamp_in(zone: &Zone, at: &str) -> String {
        let at = utc(at);
        stamp(at.to_offset(offset_in(zone, at).expect("offset")))
    }

    fn calendar(zone: &Zone, at: &str) -> (u8, usize) {
        calendar_in(zone, utc(at).unix_timestamp()).expect("calendar")
    }

    /// Regression (2026-11-26): the date was read with `now_local`, which
    /// fails in a process with threads; it must answer here, from a thread
    /// that is not the only one.
    #[test]
    fn the_local_date_is_read_from_any_thread() {
        let at = OffsetDateTime::now_utc();
        let threads: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(move || offset_at(at)))
            .collect();
        for thread in threads {
            assert!(
                thread.join().expect("thread").is_some(),
                "the offset is read with threads running"
            );
        }
        assert_eq!(date_stamp(at).len(), 10);
    }

    /// With no setting every reading is the C library's, as before the
    /// setting existed.
    #[cfg(unix)]
    #[test]
    fn the_system_zone_reads_exactly_what_localtime_r_reads() {
        let start = utc("2026-01-01T00:00:00Z").unix_timestamp();
        // Every 7 hours 13 minutes over a year: all hours, weekdays and both
        // sides of any DST change the host's zone has.
        for step in 0..1200_i64 {
            let seconds = start + step * (7 * 3600 + 13 * 60);
            let tm = system_tm(seconds).expect("localtime_r");
            let at = OffsetDateTime::from_unix_timestamp(seconds).expect("time");
            let offset = offset_in(&Zone::System, at).expect("offset");
            // c_long is 32-bit on some supported Unix targets.
            #[allow(clippy::useless_conversion)]
            let gmtoff = i64::from(tm.tm_gmtoff);
            assert_eq!(i64::from(offset.whole_seconds()), gmtoff);
            assert_eq!(
                calendar_in(&Zone::System, seconds),
                Some((
                    ((tm.tm_wday + 6) % 7) as u8,
                    (tm.tm_hour * 60 + tm.tm_min) as usize
                ))
            );
            let local = at.to_offset(offset);
            assert_eq!(i32::from(local.day()), tm.tm_mday);
            assert_eq!(i32::from(u8::from(local.month())), tm.tm_mon + 1);
            assert_eq!(local.year(), tm.tm_year + 1900);
        }
    }

    #[test]
    fn tokyo_has_no_dst_and_moves_the_date_at_15_utc() {
        let tokyo = zone("Asia/Tokyo");
        for at in ["2026-01-15T03:00:00Z", "2026-07-15T03:00:00Z"] {
            assert_eq!(minutes(&tokyo, at), 9 * 60);
        }
        assert_eq!(stamp_in(&tokyo, "2026-12-20T14:59:59Z"), "2026-12-20");
        assert_eq!(stamp_in(&tokyo, "2026-12-20T15:00:00Z"), "2026-12-21");
        // Sunday 23:59 UTC is Monday 08:59 in Tokyo.
        assert_eq!(calendar(&tokyo, "2026-12-20T23:59:00Z"), (0, 8 * 60 + 59));
    }

    #[test]
    fn new_york_skips_and_repeats_an_hour() {
        let new_york = zone("America/New_York");
        // 8 Mar 2026: 01:59 EST is followed by 03:00 EDT (02:xx never exists).
        assert_eq!(minutes(&new_york, "2026-03-08T06:59:00Z"), -300);
        assert_eq!(calendar(&new_york, "2026-03-08T06:59:00Z"), (6, 119));
        assert_eq!(minutes(&new_york, "2026-03-08T07:00:00Z"), -240);
        assert_eq!(calendar(&new_york, "2026-03-08T07:00:00Z"), (6, 180));
        // 1 Nov 2026: 01:30 happens twice, first EDT then EST.
        assert_eq!(calendar(&new_york, "2026-11-01T05:30:00Z"), (6, 90));
        assert_eq!(calendar(&new_york, "2026-11-01T06:30:00Z"), (6, 90));
        assert_eq!(minutes(&new_york, "2026-11-01T05:30:00Z"), -240);
        assert_eq!(minutes(&new_york, "2026-11-01T06:30:00Z"), -300);
        // Before midnight UTC it is still the previous day.
        assert_eq!(stamp_in(&new_york, "2026-12-21T04:59:59Z"), "2026-12-20");
        assert_eq!(stamp_in(&new_york, "2026-12-21T05:00:00Z"), "2026-12-21");
    }

    #[test]
    fn lord_howe_changes_by_half_an_hour() {
        let lord_howe = zone("Australia/Lord_Howe");
        // +11:00 in its summer, +10:30 in its winter.
        assert_eq!(minutes(&lord_howe, "2026-01-15T00:00:00Z"), 11 * 60);
        assert_eq!(minutes(&lord_howe, "2026-07-15T00:00:00Z"), 10 * 60 + 30);
        // Summer time ends on 5 Apr 2026 at 02:00 local: 01:45 happens twice.
        assert_eq!(calendar(&lord_howe, "2026-04-04T14:45:00Z"), (6, 105));
        assert_eq!(calendar(&lord_howe, "2026-04-04T15:15:00Z"), (6, 105));
        // It starts on 4 Oct 2026 at 02:00 local: 02:00–02:29 never exist.
        assert_eq!(calendar(&lord_howe, "2026-10-03T15:29:00Z"), (6, 119));
        assert_eq!(calendar(&lord_howe, "2026-10-03T15:30:00Z"), (6, 150));
        assert_eq!(
            effective_in(&lord_howe, utc("2026-07-15T00:00:00Z")),
            EffectiveZone {
                name: Some("Australia/Lord_Howe".into()),
                source: ZoneSource::Setting,
                utc_offset_minutes: 630,
                abbreviation: "+1030".into(),
            }
        );
    }

    #[test]
    fn valid_names_are_accepted_in_their_canonical_form() {
        for (given, canonical) in [
            ("Asia/Tokyo", "Asia/Tokyo"),
            ("  Asia/Tokyo  ", "Asia/Tokyo"),
            ("asia/tokyo", "Asia/Tokyo"),
            ("UTC", "UTC"),
            ("Etc/GMT+5", "Etc/GMT+5"),
            (
                "America/Argentina/Buenos_Aires",
                "America/Argentina/Buenos_Aires",
            ),
            ("America/New_York", "America/New_York"),
            ("Australia/Lord_Howe", "Australia/Lord_Howe"),
            ("Europe/Berlin", "Europe/Berlin"),
        ] {
            assert_eq!(validate(given), Ok(Some(canonical.to_owned())), "{given}");
        }
        assert_eq!(validate(""), Ok(None), "empty means the system zone");
    }

    #[test]
    fn offsets_posix_rules_and_unknown_names_are_refused() {
        for blank in [" ", "   ", "\t\n"] {
            assert_eq!(validate(blank), Err(ZoneError::Blank), "{blank:?}");
        }
        for offset in ["+09:00", "-0330", "+9", "UTC+9", "GMT-05:00", "utc+09:00"] {
            assert!(
                matches!(validate(offset), Err(ZoneError::Offset(_))),
                "{offset}"
            );
        }
        for rule in [
            "EST5EDT",
            "CST6CDT",
            "JST-9",
            "EST5EDT,M3.2.0/2,M11.1.0/2",
            "<+09>-9",
            "GMT0",
        ] {
            assert!(
                matches!(validate(rule), Err(ZoneError::PosixRule(_))),
                "{rule}"
            );
        }
        for unknown in [
            "Mars/Base",
            "Asia/Tokio",
            "Etc/Unknown",
            "/etc/passwd",
            "../Asia/Tokyo",
            "Asia/Tokyo\0",
            "Asia Tokyo",
            "Ásia/Tokyo",
            "posix/Asia/Tokyo",
        ] {
            assert!(
                matches!(validate(unknown), Err(ZoneError::Unknown(_))),
                "{unknown:?}"
            );
        }
        let long = format!("America/{}", "A".repeat(MAX_ZONE_NAME_LEN));
        assert_eq!(validate(&long), Err(ZoneError::TooLong));
        let message = validate("+09:00").expect_err("refused").to_string();
        assert!(message.contains("Asia/Tokyo"), "{message}");
    }

    #[test]
    fn a_refused_name_leaves_the_setting_as_it_was() {
        let _zone = testing::change_blocking();
        assert_eq!(set_zone(Some("Asia/Tokyo")), Ok(Some("Asia/Tokyo".into())));
        assert!(set_zone(Some("EST5EDT")).is_err());
        assert!(set_zone(Some("   ")).is_err());
        assert_eq!(zone_setting().as_deref(), Some("Asia/Tokyo"));
        assert_eq!(set_zone(Some("")), Ok(None), "empty clears it");
        assert_eq!(zone_setting(), None);
    }

    /// A change applies to the next reading on every thread, with nothing
    /// restarted.
    #[test]
    fn a_new_zone_applies_live_on_every_thread() {
        let _zone = testing::change_blocking();
        let at = utc("2026-12-20T16:30:00Z");
        let read = move || {
            std::thread::spawn(move || {
                (
                    date_stamp(at),
                    calendar_at(at.unix_timestamp()),
                    offset_at(at).map(UtcOffset::whole_minutes),
                    effective_at(at),
                )
            })
            .join()
            .expect("thread")
        };
        set_zone(Some("Asia/Tokyo")).expect("valid");
        let (day, calendar, offset, effective) = read();
        assert_eq!(day, "2026-12-21");
        assert_eq!(calendar, Some((0, 90)), "Monday 01:30");
        assert_eq!(offset, Some(540));
        assert_eq!(effective.name.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(effective.source, ZoneSource::Setting);
        assert_eq!(effective.abbreviation, "JST");

        set_zone(Some("America/New_York")).expect("valid");
        let (day, calendar, offset, effective) = read();
        assert_eq!(day, "2026-12-20");
        assert_eq!(calendar, Some((6, 11 * 60 + 30)), "Sunday 11:30");
        assert_eq!(offset, Some(-300));
        assert_eq!(effective.abbreviation, "EST");
        assert_eq!(effective.utc_offset_minutes, -300);

        set_zone(None).expect("system");
        let (day, calendar, offset, effective) = read();
        assert_eq!(day, stamp_system(at));
        assert_eq!(calendar, calendar_in(&Zone::System, at.unix_timestamp()));
        assert_eq!(
            offset,
            offset_in(&Zone::System, at).map(UtcOffset::whole_minutes)
        );
        assert_ne!(effective.source, ZoneSource::Setting);
    }

    fn stamp_system(at: OffsetDateTime) -> String {
        stamp(at.to_offset(offset_in(&Zone::System, at).expect("offset")))
    }

    /// Readers on other threads see either zone, never a torn value, while
    /// the setting changes under them.
    #[test]
    fn readers_never_block_or_fail_while_the_zone_changes() {
        let _zone = testing::change_blocking();
        let at = utc("2026-06-01T12:00:00Z");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut seen = std::collections::BTreeSet::new();
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let minutes = offset_at(at).expect("offset").whole_minutes();
                        seen.insert(minutes);
                    }
                    seen
                })
            })
            .collect();
        for round in 0..200 {
            let name = if round % 2 == 0 {
                "Asia/Tokyo"
            } else {
                "Asia/Kolkata"
            };
            set_zone(Some(name)).expect("valid");
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let system = offset_in(&Zone::System, at)
            .expect("offset")
            .whole_minutes();
        for reader in readers {
            for minutes in reader.join().expect("reader") {
                assert!([540, 330, system].contains(&minutes), "{minutes}");
            }
        }
    }

    #[test]
    fn effective_names_the_setting_with_its_offset_and_abbreviation() {
        let new_york = zone("America/New_York");
        let summer = effective_in(&new_york, utc("2026-07-01T12:00:00Z"));
        assert_eq!(summer.name.as_deref(), Some("America/New_York"));
        assert_eq!(summer.source, ZoneSource::Setting);
        assert_eq!(summer.utc_offset_minutes, -240);
        assert_eq!(summer.abbreviation, "EDT");
        let winter = effective_in(&new_york, utc("2026-12-01T12:00:00Z"));
        assert_eq!(
            (winter.utc_offset_minutes, winter.abbreviation.as_str()),
            (-300, "EST")
        );
        let kathmandu = effective_in(&zone("Asia/Kathmandu"), utc("2026-07-01T12:00:00Z"));
        assert_eq!(kathmandu.utc_offset_minutes, 5 * 60 + 45);
        assert_eq!(
            serde_json::to_value(&summer).expect("json"),
            serde_json::json!({
                "name": "America/New_York",
                "source": "setting",
                "utc_offset_minutes": -240,
                "abbreviation": "EDT",
            })
        );
    }

    /// The system zone's report matches the clock the system path reads.
    #[test]
    fn effective_without_a_setting_reports_the_system_clock() {
        let at = utc("2026-07-01T12:00:00Z");
        let effective = effective_in(&Zone::System, at);
        let offset = offset_in(&Zone::System, at).expect("offset");
        assert_eq!(
            effective.utc_offset_minutes,
            i32::from(offset.whole_minutes())
        );
        assert_ne!(effective.source, ZoneSource::Setting);
        assert!(!effective.abbreviation.is_empty());
        if effective.source == ZoneSource::Utc {
            assert_eq!(effective.name.is_some(), offset.is_utc());
        }
    }

    #[cfg(unix)]
    #[test]
    fn tz_values_are_named_when_they_are_iana_names() {
        let utc_offset = UtcOffset::UTC;
        let tokyo = UtcOffset::from_hms(9, 0, 0).expect("offset");
        assert_eq!(
            tz_zone_name("Asia/Tokyo", tokyo),
            (Some("Asia/Tokyo".into()), ZoneSource::Tz)
        );
        assert_eq!(
            tz_zone_name(":Asia/Tokyo", tokyo),
            (Some("Asia/Tokyo".into()), ZoneSource::Tz)
        );
        assert_eq!(
            tz_zone_name("/usr/share/zoneinfo/Asia/Tokyo", tokyo),
            (Some("Asia/Tokyo".into()), ZoneSource::Tz)
        );
        // A POSIX rule: the clock follows it, but it has no IANA name.
        assert_eq!(tz_zone_name("JST-9", tokyo), (None, ZoneSource::Tz));
        assert_eq!(
            tz_zone_name("EST5EDT,M3.2.0/2,M11.1.0/2", tokyo),
            (None, ZoneSource::Tz)
        );
        // An empty TZ is UTC to the C library.
        assert_eq!(
            tz_zone_name("", utc_offset),
            (Some("UTC".into()), ZoneSource::Utc)
        );
        assert_eq!(utc_fallback(tokyo), (None, ZoneSource::Utc));
    }

    #[test]
    fn numeric_abbreviations_follow_the_database_style() {
        let at = |h: i8, m: i8| numeric_abbreviation(UtcOffset::from_hms(h, m, 0).expect("offset"));
        assert_eq!(at(9, 0), "+09");
        assert_eq!(at(-3, 0), "-03");
        assert_eq!(at(5, 30), "+0530");
        assert_eq!(at(-3, -30), "-0330");
        assert_eq!(at(0, 0), "+00");
    }

    /// Where a local day starts, through DST changes at 02:00 and at
    /// midnight itself, in zones an hour and half an hour apart from UTC.
    #[test]
    fn a_local_day_starts_at_its_first_local_minute() {
        let date = |y: i32, m: u8, d: u8| {
            time::Date::from_calendar_date(y, time::Month::try_from(m).expect("month"), d)
                .expect("date")
        };
        let new_york = zone("America/New_York");
        let start_in = |zone: &Zone, day: time::Date| {
            start_of_day_with(day, |at| offset_in(zone, at)).expect("a start")
        };
        // The days DST starts and ends (at 02:00) still start at midnight.
        assert_eq!(
            start_in(&new_york, date(2026, 3, 8)),
            utc("2026-03-08T05:00:00Z")
        );
        assert_eq!(
            start_in(&new_york, date(2026, 3, 9)),
            utc("2026-03-09T04:00:00Z")
        );
        assert_eq!(
            start_in(&new_york, date(2026, 11, 1)),
            utc("2026-11-01T04:00:00Z")
        );
        assert_eq!(
            start_in(&new_york, date(2026, 11, 2)),
            utc("2026-11-02T05:00:00Z")
        );
        assert_eq!(
            start_in(&zone("Asia/Tokyo"), date(2026, 12, 24)),
            utc("2026-12-23T15:00:00Z")
        );
        // Every day of a year: its start is in it, the minute before is not.
        for name in [
            "America/Santiago",
            "Australia/Lord_Howe",
            "Europe/London",
            "Asia/Tokyo",
        ] {
            let zone = zone(name);
            let local_date =
                |at: OffsetDateTime| at.to_offset(offset_in(&zone, at).expect("offset")).date();
            let mut day = date(2026, 1, 1);
            while day.year() == 2026 {
                let start = start_in(&zone, day);
                assert_eq!(local_date(start), day, "{name} {day}");
                assert_eq!(
                    local_date(start - time::Duration::minutes(1)),
                    day.previous_day().expect("a day"),
                    "{name} {day}"
                );
                day = day.next_day().expect("a day");
            }
        }
        // Midnight skipped (00:00 jumps to 01:00): the day starts at 01:00.
        let jump = utc("2026-09-06T03:00:00Z");
        let skipped =
            |at: OffsetDateTime| UtcOffset::from_hms(if at < jump { -3 } else { -2 }, 0, 0).ok();
        assert_eq!(start_of_day_with(date(2026, 9, 6), skipped), Some(jump));
        // Midnight repeated (01:00 goes back to 00:00): the first midnight.
        let back = utc("2026-04-05T03:00:00Z");
        let repeated =
            |at: OffsetDateTime| UtcOffset::from_hms(if at < back { -2 } else { -3 }, 0, 0).ok();
        assert_eq!(
            start_of_day_with(date(2026, 4, 5), repeated),
            Some(utc("2026-04-05T02:00:00Z"))
        );
        assert_eq!(start_of_day_with(date(2026, 4, 5), |_| None), None);
    }
}
