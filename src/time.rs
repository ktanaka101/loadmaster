//! Points in time, which are Unix milliseconds everywhere, and how people
//! write and read them.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}

pub fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `0.4s`, `12s`, `3m05s`, `2h10m`.
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..10 => format!("{:.1}s", d.as_secs_f64()),
        10..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

pub fn format_ms(ms: u64) -> String {
    format_duration(Duration::from_millis(ms))
}

/// How long ago `at` was.
pub fn format_since(at: u64) -> String {
    format_ms(now().saturating_sub(at))
}

/// Local time, `2026-10-11 09:12`.
pub fn format_time(at: u64) -> String {
    // libc deprecates `time_t` on musl ahead of a change in its size.
    #[allow(deprecated)]
    let secs = libc::time_t::try_from(at / 1000).unwrap_or(libc::time_t::MAX);
    // SAFETY: an all-zero `tm` is a valid value to be overwritten.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return format!("{at} ms");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// A period ago (`90m`, `12h`, `7d`, `2w`) or a local time
/// (`2026-10-12T16:44`, `2026-10-12 16:44`, `2026-10-12`).
pub fn parse_time(text: &str) -> Result<u64, String> {
    period(text)
        .map(|period| now().saturating_sub(period))
        .or_else(|| local_time(text))
        .ok_or_else(|| {
            format!(
                "expected a period like 7d or 12h, or a local time like 2026-10-12T16:44 or \
                 2026-10-12; got `{text}`"
            )
        })
}

fn period(text: &str) -> Option<u64> {
    let minutes = match text.chars().last()? {
        'm' => 1,
        'h' => 60,
        'd' => 24 * 60,
        'w' => 7 * 24 * 60,
        _ => return None,
    };
    let number = digits(&text[..text.len() - 1])?;
    Some(number.saturating_mul(minutes * 60_000))
}

fn digits(text: &str) -> Option<u64> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

fn local_time(text: &str) -> Option<u64> {
    let (date, time) = text.split_once(['T', ' ']).unwrap_or((text, "00:00"));
    let number = |s: &str, len: usize| {
        let number = digits(s).filter(|_| s.len() == len)?;
        i32::try_from(number).ok()
    };
    let (year, month_day) = date.split_once('-')?;
    let (month, day) = month_day.split_once('-')?;
    let (hour, minute) = time.split_once(':')?;
    let (year, month, day) = (number(year, 4)?, number(month, 2)?, number(day, 2)?);
    let (hour, minute) = (number(hour, 2)?, number(minute, 2)?);
    // SAFETY: an all-zero `tm` is a valid value to fill in.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    // The C library decides whether daylight saving time applies.
    tm.tm_isdst = -1;
    // SAFETY: `tm` is valid for the duration of the call.
    let secs = unsafe { libc::mktime(&mut tm) };
    // mktime moves a time that does not exist (February 30, 24:00, an hour
    // that daylight saving time skips) to one that does.
    let moved = (tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min) != (month - 1, day, hour, minute);
    if secs == -1 || moved {
        return None;
    }
    u64::try_from(secs.max(0)).ok()?.checked_mul(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_in_time_is_a_period_ago_or_a_local_time() {
        for (text, minutes) in [("90m", 90), ("12h", 720), ("7d", 10_080), ("2w", 20_160)] {
            let ago = now() - parse_time(text).unwrap();
            assert_eq!(ago / 60_000, minutes, "{text}");
        }
        for (text, shown) in [
            ("2026-10-12T16:44", "2026-10-12 16:44"),
            ("2026-10-12 16:44", "2026-10-12 16:44"),
            ("2026-10-12", "2026-10-12 00:00"),
        ] {
            assert_eq!(format_time(parse_time(text).unwrap()), shown);
        }
        for bad in [
            "",
            "7",
            "d",
            "7s",
            "7日",
            "-1d",
            "1.5h",
            "2026-13-01",
            "2026-02-30",
            "2026-10-12T24:00",
            "2026-10-12T16:60",
            "2026-10-12T16",
            "yesterday",
        ] {
            assert!(parse_time(bad).is_err(), "{bad}");
        }
    }
}
