//! The local time zone, read safely in a process with many threads.
//!
//! `time`'s own `UtcOffset::local_offset_at` and `OffsetDateTime::now_local`
//! refuse to answer on Unix once a process has more than one thread (which
//! the backend always has): they fail, and callers fell back to UTC, so a
//! recording folder could be named by the UTC date at one moment and the
//! local date at another (2026-11-26). `localtime_r` is thread-safe.

use time::{OffsetDateTime, UtcOffset};

/// The local time zone's offset at `at` (None: it cannot be read).
pub fn offset_at(at: OffsetDateTime) -> Option<UtcOffset> {
    #[cfg(unix)]
    {
        #[allow(clippy::useless_conversion)]
        let seconds: libc::time_t = at.unix_timestamp().try_into().ok()?;
        let mut calendar = std::mem::MaybeUninit::<libc::tm>::uninit();
        // SAFETY: `localtime_r` is the thread-safe variant; it fills `tm`
        // completely when it returns non-null, and only then is it read.
        let calendar = unsafe {
            if libc::localtime_r(&seconds, calendar.as_mut_ptr()).is_null() {
                return None;
            }
            calendar.assume_init()
        };
        UtcOffset::from_whole_seconds(i32::try_from(calendar.tm_gmtoff).ok()?).ok()
    }
    #[cfg(not(unix))]
    {
        UtcOffset::local_offset_at(at).ok()
    }
}

/// `at` in the local time zone (UTC when that cannot be read).
pub fn local(at: OffsetDateTime) -> OffsetDateTime {
    offset_at(at).map_or(at, |offset| at.to_offset(offset))
}

/// The local date of `at` as `YYYY-MM-DD`: a recording folder's name.
pub fn date_stamp(at: OffsetDateTime) -> String {
    let local = local(at);
    format!(
        "{:04}-{:02}-{:02}",
        local.year(),
        u8::from(local.month()),
        local.day()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
