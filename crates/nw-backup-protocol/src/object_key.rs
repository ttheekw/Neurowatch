//! Names of sealed objects.
//!
//! A sealed track's objects are stored under the
//! [`object_prefix`](crate::messages::TrackOpened::object_prefix) its ingest
//! gives (`"<prefix><org>/<camera>/"`), and the recorder names each one:
//!
//! ```text
//! <object_prefix><YYYY-MM-DD>/<HHMMSS>Z-<epoch:016x>-o<n>.mp4
//! ```
//!
//! with the UTC date and time of the object's start (its first keyframe's
//! arrival, to the second), the track's epoch and the object's number in the
//! epoch. That is the layout of the files an ingest seals itself
//! (`…-p<part>-<piece>.mp4`); `-o` keeps the two apart. The name is bound
//! into the object's sealing, so recorder and ingest must agree on it byte
//! for byte.

/// The key of sealed object number `object` of a track's `epoch`, which
/// starts at `start_us` (µs since the Unix epoch).
pub fn sealed_object_key(object_prefix: &str, start_us: i64, epoch: u64, object: u32) -> String {
    let at = UtcTime::from_unix_us(start_us);
    format!(
        "{object_prefix}{:04}-{:02}-{:02}/{:02}{:02}{:02}Z-{epoch:016x}-o{object}.mp4",
        at.year, at.month, at.day, at.hour, at.minute, at.second
    )
}

/// A UTC date (proleptic Gregorian) and time of day, to the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UtcTime {
    year: i64,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
}

impl UtcTime {
    /// The second `unix_us` falls in (times before 1970 count back from it).
    fn from_unix_us(unix_us: i64) -> Self {
        let seconds = unix_us.div_euclid(1_000_000);
        let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
        let of_day = seconds.rem_euclid(86_400);
        // In range: of_day < 86 400.
        Self {
            year,
            month,
            day,
            hour: (of_day / 3600) as u8,
            minute: (of_day / 60 % 60) as u8,
            second: (of_day % 60) as u8,
        }
    }
}

/// Year, month (1 to 12) and day (1 to 31) of `days` after 1970-01-01:
/// Howard Hinnant's `civil_from_days` (eras of 400 years, years starting on
/// 1 March so the leap day is the last day of a year). Any `i64` day count
/// from a µs time fits without overflow.
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    // In range: month 1..=12, day 1..=31.
    (year, month as u8, day as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000;

    fn utc(unix_s: i64) -> String {
        let at = UtcTime::from_unix_us(unix_s * S);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            at.year, at.month, at.day, at.hour, at.minute, at.second
        )
    }

    #[test]
    fn known_times_convert() {
        let known = [
            (0, "1970-01-01 00:00:00"),
            (-1, "1969-12-31 23:59:59"),
            (946_684_800, "2000-01-01 00:00:00"),
            // Leap days: 2000 (divisible by 400) and 2024 have one.
            (951_782_400, "2000-02-29 00:00:00"),
            (951_868_800, "2000-03-01 00:00:00"),
            (1_709_210_096, "2024-02-29 12:34:56"),
            // 2023 has none, and nor do 1900 and 2100 (centuries).
            (1_677_628_799, "2023-02-28 23:59:59"),
            (1_677_628_800, "2023-03-01 00:00:00"),
            (-2_203_891_201, "1900-02-28 23:59:59"),
            (-2_203_891_200, "1900-03-01 00:00:00"),
            (4_107_542_399, "2100-02-28 23:59:59"),
            (4_107_542_400, "2100-03-01 00:00:00"),
            // Month and year ends.
            (1_777_593_599, "2026-04-30 23:59:59"),
            (1_777_593_600, "2026-05-01 00:00:00"),
            (1_798_761_599, "2026-12-31 23:59:59"),
            (1_798_761_600, "2027-01-01 00:00:00"),
        ];
        for (unix_s, expected) in known {
            assert_eq!(utc(unix_s), expected, "{unix_s}");
        }
        // Within a second, the second it is in (before 1970 too).
        assert_eq!(UtcTime::from_unix_us(-1), UtcTime::from_unix_us(-S));
        assert_eq!(UtcTime::from_unix_us(S - 1), UtcTime::from_unix_us(0));
        // The extremes do not overflow.
        let max = UtcTime::from_unix_us(i64::MAX);
        assert_eq!((max.hour, max.minute, max.second), (4, 0, 54));
        let min = UtcTime::from_unix_us(i64::MIN);
        assert_eq!((min.hour, min.minute, min.second), (19, 59, 5));
    }

    fn leap(year: i64) -> bool {
        year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
    }

    fn days_in(year: i64, month: u8) -> u8 {
        match month {
            2 if leap(year) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    /// Day by day over more than two 400-year eras on each side of 1970,
    /// every day follows the one before by the calendar's rules.
    #[test]
    fn every_day_follows_the_one_before() {
        let mut before = civil_from_days(-300_000);
        for days in -299_999..300_000 {
            let (year, month, day) = before;
            let expected = if day < days_in(year, month) {
                (year, month, day + 1)
            } else if month < 12 {
                (year, month + 1, 1)
            } else {
                (year + 1, 1, 1)
            };
            let now = civil_from_days(days);
            assert_eq!(now, expected, "day {days}");
            before = now;
        }
    }

    #[test]
    fn keys_have_the_ingest_s_layout() {
        let prefix = "backup/org-1/cam-1/";
        // 1.5 s before 2026-12-13 00:00:00 UTC: named by the second it is in.
        let start_us = 1_797_120_000 * S - 1_500_000;
        assert_eq!(
            sealed_object_key(prefix, start_us, 0x0123_4567_89ab_cdef, 0),
            "backup/org-1/cam-1/2026-12-12/235958Z-0123456789abcdef-o0.mp4"
        );
        assert_eq!(
            sealed_object_key(prefix, 1_797_120_000 * S, 1, u32::MAX),
            "backup/org-1/cam-1/2026-12-13/000000Z-0000000000000001-o4294967295.mp4"
        );
        assert_eq!(
            sealed_object_key("", 0, u64::MAX, 7),
            "1970-01-01/000000Z-ffffffffffffffff-o7.mp4"
        );
    }
}
