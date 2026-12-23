//! ISO 8601 instants as milliseconds since the epoch.

const DAY: i64 = 86_400_000;

/// Days since the epoch of a proleptic Gregorian date.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The date of a day number: the inverse of [`days`].
fn date(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, doy - (153 * mp + 2) / 5 + 1)
}

/// `digits` decimal digits off the front of `s`.
fn take(s: &mut &str, digits: usize) -> Option<i64> {
    let head = s
        .get(..digits)
        .filter(|h| h.bytes().all(|b| b.is_ascii_digit()))?;
    *s = &s[digits..];
    head.parse().ok()
}

fn skip(s: &mut &str, c: char) -> Option<()> {
    *s = s.strip_prefix(c)?;
    Some(())
}

/// `YYYY-MM-DD`, or that with `THH:MM[:SS[.fff]]` and an optional `Z` or
/// `±HH:MM` (none: UTC).
pub fn parse(text: &str) -> Option<i64> {
    let s = &mut &*text;
    let y = take(s, 4)?;
    skip(s, '-')?;
    let m = take(s, 2).filter(|m| (1..=12).contains(m))?;
    skip(s, '-')?;
    let d = take(s, 2).filter(|d| *d >= 1)?;
    let start = days(y, m, d);
    if date(start) != (y, m, d) {
        return None;
    }
    if s.is_empty() {
        return Some(start * DAY);
    }
    skip(s, 'T')?;
    let h = take(s, 2).filter(|h| *h <= 23)?;
    skip(s, ':')?;
    let min = take(s, 2).filter(|m| *m <= 59)?;
    let (mut sec, mut ms) = (0, 0);
    if skip(s, ':').is_some() {
        sec = take(s, 2).filter(|x| *x <= 59)?;
        if skip(s, '.').is_some() {
            let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let digits = &s[..end];
            ms = format!("{digits:0<3}").get(..3)?.parse().ok()?;
            if digits.is_empty() {
                return None;
            }
            *s = &s[end..];
        }
    }
    let offset = if s.is_empty() || *s == "Z" {
        0
    } else {
        let sign = if skip(s, '+').is_some() {
            1
        } else {
            skip(s, '-').map(|()| -1)?
        };
        let h = take(s, 2).filter(|h| *h <= 23)?;
        skip(s, ':')?;
        let m = take(s, 2).filter(|m| *m <= 59)?;
        s.is_empty().then_some(sign * (h * 60 + m) * 60_000)?
    };
    Some(start * DAY + ((h * 60 + min) * 60 + sec) * 1000 + ms - offset)
}

pub fn iso(ms: i64) -> String {
    let (y, m, d) = date(ms.div_euclid(DAY));
    let t = ms.rem_euclid(DAY);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        t / 3_600_000,
        t / 60_000 % 60,
        t / 1000 % 60,
        t % 1000
    )
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instants_round_trip() {
        for (text, ms) in [
            ("1970-01-01T00:00:00.000Z", 0),
            ("2026-12-23T16:01:02.345Z", 1_798_041_662_345),
            ("2024-02-29T23:59:59.999Z", 1_709_251_199_999),
            ("1969-12-31T23:59:59.000Z", -1000),
        ] {
            assert_eq!(parse(text), Some(ms), "{text}");
            assert_eq!(iso(ms), text);
        }
        assert_eq!(parse("2026-11-16"), parse("2026-11-16T00:00Z"));
        assert_eq!(parse("2026-11-16T02:00:00+02:00"), parse("2026-11-16"));
        assert_eq!(
            parse("2026-11-16T00:00:00.123456+00:00").map(|t| t % 1000),
            Some(123)
        );
        for bad in [
            "",
            "bad",
            "2026-13-01",
            "2026-02-30",
            "2026-11-16T25:00Z",
            "2026-11-16T00:00:00.Z",
            "2026-11-16T00:00:00+1",
            "2026-11-16T00:00Zx",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
