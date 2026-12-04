/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! Arrow/chrono-compatible timestamp parsing shared by OTLP and JSON ingest.

use arrow_cast::parse::string_to_datetime;
use chrono::{DateTime, Utc};

/// Parses a string that both chrono (for schema inference) and Arrow (for batch
/// decoding) accept as a timestamp. The two sets differ both ways: chrono takes
/// RFC 2822, Arrow takes a bare date, a compact time and named time zones.
///
/// Arrow is asked first, as its result is the value. The usual shapes of a
/// timestamp are then known to be accepted by chrono whenever Arrow accepted
/// them (see `is_canonical_timestamp`), so only an unusual string is parsed
/// again, by up to six chrono parsers.
#[inline]
pub fn parse_compatible_timestamp(value: &str) -> Option<DateTime<Utc>> {
    let parsed = string_to_datetime(&Utc, value).ok()?;
    (is_canonical_timestamp(value) || chrono_accepts_timestamp(value)).then_some(parsed)
}

pub fn chrono_accepts_timestamp(s: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(s).is_ok()
        || chrono::DateTime::parse_from_rfc2822(s).is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").is_ok()
}

/// Whether `s` has one of the shapes
///
/// - `YYYY-MM-DD(T| )hh:mm:ss[.f]`
/// - `YYYY-MM-DD(T| )hh:mm:ss[.f](Z|z)`
/// - `YYYY-MM-DD(T| )hh:mm:ss[.f](+|-)hh:mm`, with offset minutes below 60
///
/// with seconds below 60 and `f` one or more digits. Only the shape is
/// checked, not that the date or the time exists.
///
/// For a string of such a shape that Arrow parses, `chrono_accepts_timestamp`
/// holds: Arrow has then checked that the date and the time exist and that the
/// offset is less than a day, which is all chrono asks beyond the shape. The
/// first shape is one of the naive formats (whose `%.f` takes any number of
/// digits), the other two are RFC 3339. Offset minutes of 60 or more, which
/// Arrow takes and chrono refuses, are left out, as are leap seconds and the
/// separator `t`, which no naive format takes.
#[inline]
pub fn is_canonical_timestamp(s: &str) -> bool {
    let bytes = s.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if bytes.len() < 19
        || !(digits(0..4) && digits(5..7) && digits(8..10))
        || !(digits(11..13) && digits(14..16) && digits(17..19))
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[17] > b'5'
    {
        return false;
    }
    let mut rest = &bytes[19..];
    if let [b'.', fraction @ ..] = rest {
        let len = fraction.iter().take_while(|b| b.is_ascii_digit()).count();
        if len == 0 {
            return false;
        }
        rest = &fraction[len..];
    }
    match rest {
        [] | [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            h1.is_ascii_digit()
                && h2.is_ascii_digit()
                && matches!(m1, b'0'..=b'5')
                && m2.is_ascii_digit()
        }
        _ => false,
    }
}
