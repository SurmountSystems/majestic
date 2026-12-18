//! Small date helpers for ingest and search display. No time-zone database:
//! UTC math is done here, and local display uses the C library's `localtime_r`.

/// Days since 1970-01-01 to (year, month, day). Proleptic Gregorian.
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// (year, month, day) to days since 1970-01-01.
pub(crate) fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = i64::from(month);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-07-12T18:58:28.415Z` from Unix milliseconds.
pub(crate) fn rfc3339_utc_from_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn digits(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Unix seconds from `YYYY-MM-DD[T ]HH:MM[:SS[.fff]]` with a `Z` or `±HH:MM` zone.
/// `None` when there is no zone (the clock time is unknown).
pub(crate) fn parse_iso_unix(text: &str) -> Option<i64> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() < 16 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if bytes[10] != b'T' && bytes[10] != b' ' {
        return None;
    }
    let year = digits(&text[0..4])?;
    let month = u32::try_from(digits(&text[5..7])?).ok()?;
    let day = u32::try_from(digits(&text[8..10])?).ok()?;
    let hour = digits(&text[11..13])?;
    let minute = digits(&text[14..16])?;
    let mut rest = &text[16..];
    let mut second = 0;
    if let Some(after) = rest.strip_prefix(':') {
        second = digits(after.get(0..2)?)?;
        rest = &after[2..];
        if let Some(fraction) = rest.strip_prefix('.') {
            let end = fraction
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(fraction.len());
            rest = &fraction[end..];
        }
    }
    let offset = if rest == "Z" || rest == "z" {
        0
    } else {
        let sign = rest.chars().next().filter(|ch| *ch == '+' || *ch == '-')?;
        let zone = rest[1..].replace(':', "");
        if zone.len() != 4 {
            return None;
        }
        let hours = digits(&zone[0..2])?;
        let minutes = digits(&zone[2..4])?;
        let total = hours * 3600 + minutes * 60;
        if sign == '-' { -total } else { total }
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

/// Unix seconds from X's `Wed Oct 10 20:19:24 +0000 2018` form.
pub(crate) fn parse_twitter_unix(text: &str) -> Option<i64> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 6 {
        return None;
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.iter().position(|name| *name == parts[1])? as u32 + 1;
    let day = u32::try_from(digits(parts[2])?).ok()?;
    let clock: Vec<&str> = parts[3].split(':').collect();
    if clock.len() != 3 {
        return None;
    }
    let year = digits(parts[5])?;
    let iso = format!(
        "{year:04}-{month:02}-{day:02}T{}:{}:{}{}:{}",
        clock[0],
        clock[1],
        clock[2],
        parts[4].get(0..3)?,
        parts[4].get(3..5)?
    );
    parse_iso_unix(&iso)
}

/// Unix seconds from a number that may be seconds, milliseconds, or microseconds.
pub(crate) fn unix_from_number(value: f64) -> Option<i64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let secs = if value > 1e14 {
        value / 1e6
    } else if value > 1e11 {
        value / 1e3
    } else {
        value
    };
    // Plausible range: 1990 to 2100.
    if !(631_152_000.0..4_102_444_800.0).contains(&secs) {
        return None;
    }
    Some(secs as i64)
}

/// `YYYY-MM-DD HH:MM` in the local time zone of this process.
pub(crate) fn local_minutes(unix: i64) -> String {
    #[cfg(unix)]
    {
        let time = unix as libc::time_t;
        // SAFETY: localtime_r writes only into the tm we pass and reads time.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { !libc::localtime_r(&time, &mut tm).is_null() };
        if ok {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}",
                i64::from(tm.tm_year) + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min
            );
        }
    }
    let days = unix.div_euclid(86_400);
    let rem = unix.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// Display form of a timestamp string from any ingester. Zoned ISO, digits,
/// and X dates become local time. A zoneless ISO date-time prints as written.
pub(crate) fn display_text(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(unix) = parse_iso_unix(text) {
        return Some(local_minutes(unix));
    }
    if let Some(number) = digits(text) {
        return unix_from_number(number as f64).map(local_minutes);
    }
    if let Ok(number) = text.parse::<f64>() {
        return unix_from_number(number).map(local_minutes);
    }
    if let Some(unix) = parse_twitter_unix(text) {
        return Some(local_minutes(unix));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        let end = if bytes.len() >= 16 { 16 } else { 10 };
        return Some(text[..end].replace('T', " "));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in [-1_000_000, -1, 0, 1, 19_000, 20_646, 2_000_000] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn rfc3339_from_signal_millis() {
        assert_eq!(
            rfc3339_utc_from_millis(1_783_837_108_415),
            "2026-07-12T06:18:28.415Z"
        );
        assert_eq!(rfc3339_utc_from_millis(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn parses_zoned_iso_and_twitter() {
        assert_eq!(parse_iso_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_unix("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(
            parse_iso_unix("2026-07-12T06:18:28.415Z"),
            Some(1_783_837_108)
        );
        assert_eq!(parse_iso_unix("2026-03-19T12:00:00"), None);
        assert_eq!(
            parse_twitter_unix("Thu Jan 01 00:00:10 +0000 1970"),
            Some(10)
        );
    }

    #[test]
    fn number_units() {
        assert_eq!(unix_from_number(1_783_837_108.0), Some(1_783_837_108));
        assert_eq!(unix_from_number(1_783_837_108_415.0), Some(1_783_837_108));
        assert_eq!(unix_from_number(42.0), None);
    }

    #[test]
    fn zoneless_iso_prints_as_written() {
        assert_eq!(
            display_text("2026-03-19T12:34:56").as_deref(),
            Some("2026-03-19 12:34")
        );
        assert_eq!(display_text("hello"), None);
    }
}
