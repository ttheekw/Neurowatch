//! UTC times as Unix seconds: DER `UTCTime`/`GeneralizedTime`, the RFC 3339
//! times of the trust root, and formatting for messages.

use crate::der::tag;

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date of a day number from [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn unix(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> Option<i64> {
    let valid = (1..=12).contains(&month)
        && (1..=days_in_month(year, month)).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..60).contains(&second);
    valid.then(|| days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// A run of ASCII digits as a number.
fn number(digits: &[u8]) -> Option<i64> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    digits.iter().try_fold(0i64, |n, &d| {
        n.checked_mul(10)?.checked_add(i64::from(d - b'0'))
    })
}

/// Splits `text` into fields of the given widths.
fn fields<const N: usize>(text: &[u8], widths: [usize; N]) -> Option<([i64; N], &[u8])> {
    let mut out = [0i64; N];
    let mut rest = text;
    for (slot, width) in out.iter_mut().zip(widths) {
        let (digits, after) = rest.split_at_checked(width)?;
        *slot = number(digits)?;
        rest = after;
    }
    Some((out, rest))
}

/// Accepts nothing, or a dot and at least one digit (fractions are dropped).
fn fraction(rest: &[u8]) -> Option<&[u8]> {
    match rest.strip_prefix(b".") {
        Some(after) => {
            let digits = after.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                return None;
            }
            after.get(digits..)
        }
        None => Some(rest),
    }
}

/// A DER `UTCTime` or `GeneralizedTime` in UTC.
pub(crate) fn from_der(time_tag: u8, value: &[u8]) -> Option<i64> {
    match time_tag {
        tag::UTC_TIME => {
            let ([yy, mo, d, h, mi, s], rest) = fields(value, [2, 2, 2, 2, 2, 2])?;
            if rest != b"Z" {
                return None;
            }
            let year = if yy < 50 { 2000 + yy } else { 1900 + yy };
            unix(year, mo, d, h, mi, s)
        }
        tag::GENERALIZED_TIME => {
            let ([y, mo, d, h, mi, s], rest) = fields(value, [4, 2, 2, 2, 2, 2])?;
            if fraction(rest)? != b"Z" {
                return None;
            }
            unix(y, mo, d, h, mi, s)
        }
        _ => None,
    }
}

/// An RFC 3339 time such as `2022-04-13T20:06:15.000Z` or `...+02:00`.
pub(crate) fn from_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let (date, rest) = bytes.split_at_checked(10)?;
    let (y, rest_date) = fields(date, [4])?;
    let [y] = y;
    let rest_date = rest_date.strip_prefix(b"-")?;
    let ([mo], rest_date) = fields(rest_date, [2])?;
    let rest_date = rest_date.strip_prefix(b"-")?;
    let ([d], rest_date) = fields(rest_date, [2])?;
    if !rest_date.is_empty() {
        return None;
    }
    let rest = rest.strip_prefix(b"T")?;
    let ([h], rest) = fields(rest, [2])?;
    let rest = rest.strip_prefix(b":")?;
    let ([mi], rest) = fields(rest, [2])?;
    let rest = rest.strip_prefix(b":")?;
    let ([s], rest) = fields(rest, [2])?;
    let zone = fraction(rest)?;
    let base = unix(y, mo, d, h, mi, s)?;
    if zone == b"Z" {
        return Some(base);
    }
    let (sign, offset) = zone.split_first()?;
    let ([oh], offset) = fields(offset, [2])?;
    let offset = offset.strip_prefix(b":")?;
    let ([om], offset) = fields(offset, [2])?;
    if !offset.is_empty() || oh > 23 || om > 59 {
        return None;
    }
    let seconds = oh * 3_600 + om * 60;
    match *sign {
        b'+' => Some(base - seconds),
        b'-' => Some(base + seconds),
        _ => None,
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn format_utc(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let in_day = seconds.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z",
        in_day / 3_600,
        in_day % 3_600 / 60,
        in_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_instants() {
        assert_eq!(from_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(from_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600));
        assert_eq!(
            from_rfc3339("2026-06-01T00:00:00.123Z"),
            Some(1_780_272_000)
        );
        assert_eq!(
            from_rfc3339("2026-06-01T02:00:00+02:00"),
            Some(1_780_272_000)
        );
        assert_eq!(
            from_rfc3339("2026-05-31T22:00:00-02:00"),
            Some(1_780_272_000)
        );
        assert_eq!(
            from_der(tag::GENERALIZED_TIME, b"20260601000000Z"),
            Some(1_780_272_000)
        );
        assert_eq!(
            from_der(tag::GENERALIZED_TIME, b"20260601000000.5Z"),
            Some(1_780_272_000)
        );
        assert_eq!(
            from_der(tag::UTC_TIME, b"260601000000Z"),
            Some(1_780_272_000)
        );
        assert_eq!(from_der(tag::UTC_TIME, b"700101000000Z"), Some(0));
        assert_eq!(from_der(tag::UTC_TIME, b"000229120000Z"), Some(951_825_600));
    }

    #[test]
    fn refuses_bad_times() {
        for text in [
            "2026-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01 00:00:00Z",
            "2026-01-01T00:00:00.Z",
            "2026-01-01T00:00:00+0200",
            "2026-1-01T00:00:00Z",
            "",
        ] {
            assert_eq!(from_rfc3339(text), None, "{text}");
        }
        assert_eq!(from_der(tag::UTC_TIME, b"2606010000Z"), None);
        assert_eq!(from_der(tag::UTC_TIME, b"260601000000+0100"), None);
        assert_eq!(from_der(tag::GENERALIZED_TIME, b"20260601000000"), None);
        assert_eq!(from_der(tag::OCTET_STRING, b"20260601000000Z"), None);
    }

    #[test]
    fn formats_round_trip() {
        for seconds in [0, 951_825_600, 1_780_272_000, 4_102_444_799] {
            assert_eq!(from_rfc3339(&format_utc(seconds)), Some(seconds));
        }
        assert_eq!(format_utc(1_780_272_000), "2026-06-01T00:00:00Z");
    }
}
