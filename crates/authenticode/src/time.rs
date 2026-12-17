//! Times as certificates and timestamps write them, UTCTime and
//! GeneralizedTime, in seconds since the Unix epoch.
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch, negative before it.
pub(crate) fn seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_secs()).map_or(i64::MIN, |s| -s),
    }
}

/// The time the GeneralizedTime `text` (`YYYYMMDDhhmmss[.s]Z`) names, in
/// seconds since the Unix epoch.
pub(crate) fn generalized_time(text: &str) -> Option<i64> {
    let (whole, rest) = text.split_at_checked(14)?;
    if !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let number = |start: usize, end: usize| whole[start..end].parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(4, 6)?, number(6, 8)?);
    let (hour, minute, second) = (number(8, 10)?, number(10, 12)?, number(12, 14)?);
    let zone = match rest.strip_prefix('.') {
        Some(fraction) => {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            &fraction[digits..]
        }
        None => rest,
    };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    let valid = zone == "Z"
        && (1..=days_in_month).contains(&day)
        && hour < 24
        && minute < 60
        // A leap second.
        && second <= 60;
    valid.then(|| days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The time the UTCTime `text` (`YYMMDDhhmmssZ`) names, in seconds since
/// the Unix epoch. As RFC 5280 has it, a year from 50 is in the 1900s and
/// an earlier one in the 2000s.
pub(crate) fn utc_time(text: &str) -> Option<i64> {
    let year = text.get(..2)?;
    if text.len() != 13 || !year.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let century = if year < "50" { "20" } else { "19" };
    generalized_time(&format!("{century}{text}"))
}

/// `seconds` since the Unix epoch as a GeneralizedTime, as a stand-in
/// authority writes it.
#[cfg(any(test, feature = "testing"))]
pub(crate) fn generalized(seconds: i64) -> String {
    let (year, month, day, hour, minute, second) = fields(seconds);
    format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z")
}

/// `seconds` since the Unix epoch as people read it, for messages:
/// `2026-12-17 20:26:14 UTC`.
pub(crate) fn readable(seconds: i64) -> String {
    let (year, month, day, hour, minute, second) = fields(seconds);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// The year, month, day, hour, minute and second `seconds` since the Unix
/// epoch falls in.
fn fields(seconds: i64) -> (i64, i64, i64, i64, i64, i64) {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let second = seconds.rem_euclid(86_400);
    (
        year,
        month,
        day,
        second / 3600,
        second % 3600 / 60,
        second % 60,
    )
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar
/// (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_generalized_times() {
        assert_eq!(generalized_time("19700101000000Z"), Some(0));
        assert_eq!(generalized_time("20261217120000Z"), Some(1_797_508_800));
        assert_eq!(generalized_time("20261217120000.123Z"), Some(1_797_508_800));
        assert_eq!(generalized_time("20240229235960Z"), Some(1_709_251_200));
        assert_eq!(generalized_time("20000229000000Z"), Some(951_782_400));
        assert_eq!(generalized_time("20261231000000Z"), Some(1_798_675_200));
        for wrong in [
            "",
            "20261217120000",
            "20261217120000+0100",
            "2026121712000Z",
            "20261217120000.Z",
            "20261317120000Z",
            "20261200120000Z",
            "20261217240000Z",
            "2026121712x000Z",
            // Days the month doesn't have.
            "20261131120000Z",
            "20260431120000Z",
            "20260230120000Z",
            "20260229120000Z",
            "19000229120000Z",
            "20261232120000Z",
        ] {
            assert_eq!(generalized_time(wrong), None, "{wrong}");
        }
        for seconds in [0, 1_797_508_800, 951_782_400, -86_400, 4_102_444_799] {
            assert_eq!(
                generalized_time(&generalized(seconds)),
                Some(seconds),
                "{seconds}"
            );
        }
    }

    #[test]
    fn reads_utc_times() {
        assert_eq!(utc_time("261217120000Z"), Some(1_797_508_800));
        assert_eq!(utc_time("491231235959Z"), Some(2_524_607_999));
        assert_eq!(utc_time("500101000000Z"), Some(-631_152_000));
        assert_eq!(utc_time("700101000000Z"), Some(0));
        for wrong in [
            "",
            "2612171200Z",
            "261217120000",
            "261217120000.5Z",
            "20261217120000Z",
            "261317120000Z",
            "260229120000Z",
            "x61217120000Z",
            "é1217120000Z",
        ] {
            assert_eq!(utc_time(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn writes_times_people_read() {
        assert_eq!(readable(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(readable(1_797_539_174), "2026-12-17 20:26:14 UTC");
        assert_eq!(readable(-1), "1969-12-31 23:59:59 UTC");
    }
}
