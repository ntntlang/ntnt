//! NTNT's existing PostgreSQL temporal literal and row-string conventions.
//! The `time` types validate the calendar and provide the driver's binary codecs.

use std::borrow::Cow;
use std::fmt::Write as _;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

// Retain the previous range even though `time` with large-dates is wider.
// In particular, row values outside this range used to decode as Unit.
fn supported_year(year: i32) -> bool {
    (-262_143..=262_142).contains(&year)
}

fn digits(input: &mut &str, width: usize) -> Option<u32> {
    let len = input
        .bytes()
        .take(width)
        .take_while(u8::is_ascii_digit)
        .count();
    let (number, rest) = input.split_at(len);
    *input = rest;
    number.parse().ok()
}

fn field(input: &mut &str, separator: &str) -> Option<u8> {
    *input = input.trim_start();
    let value = digits(input, 2)? as u8;
    *input = input.strip_prefix(separator)?;
    Some(value)
}

fn date_prefix(input: &mut &str) -> Option<Date> {
    *input = input.trim_start();
    let (sign, width) = if let Some(rest) = input.strip_prefix('-') {
        *input = rest;
        (-1, usize::MAX)
    } else if let Some(rest) = input.strip_prefix('+') {
        *input = rest;
        (1, usize::MAX)
    } else {
        (1, 4)
    };
    let year = i32::try_from(digits(input, width)?).ok()? * sign;
    if !supported_year(year) {
        return None;
    }
    *input = input.strip_prefix('-')?;
    let month = Month::try_from(field(input, "-")?).ok()?;
    let day = field(input, "")?;
    Date::from_calendar_date(year, month, day).ok()
}

pub(super) fn parse_date(mut input: &str) -> Option<Date> {
    let date = date_prefix(&mut input)?;
    input.is_empty().then_some(date)
}

pub(super) fn parse_time(mut input: &str) -> Option<Time> {
    let hour = field(&mut input, ":")?;
    let minute = field(&mut input, ":")?;
    let second = field(&mut input, "")?;
    let mut micros = 0;
    if let Some(fraction) = input.strip_prefix('.') {
        let mut prefix = fraction;
        micros = digits(&mut prefix, 6)? * 10_u32.pow(6 - (fraction.len() - prefix.len()) as u32);
        input = prefix.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    if !input.is_empty() {
        return None;
    }
    Time::from_hms_micro(hour, minute, second, micros).ok()
}

pub(super) fn parse_timestamp(mut input: &str) -> Option<PrimitiveDateTime> {
    let date = date_prefix(&mut input)?;
    // The previous parser's space directive matches any (including zero) whitespace.
    let time = parse_time(input.strip_prefix('T').unwrap_or(input))?;
    Some(date.with_time(time))
}

pub(super) fn parse_timestamptz(input: &str) -> Option<OffsetDateTime> {
    let bytes = input.as_bytes();
    // `time` accepts any separator here, and can normalize :60 to :59.999999999.
    // Bind only the legacy separators and reject leap seconds before normalization.
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' ')) || bytes.get(17..19) == Some(b"60") {
        return None;
    }
    // Preserve U+2212 as an offset sign. `time` still checks the rest of the literal.
    let input = if let Some((prefix, suffix)) = input.split_once('−') {
        Cow::Owned(format!("{prefix}-{suffix}"))
    } else {
        Cow::Borrowed(input)
    };
    let value = OffsetDateTime::parse(&input, &Rfc3339).ok()?;
    // Truncate the fraction before subtracting the driver's epoch (2000-01-01).
    value.replace_microsecond(value.microsecond()).ok()
}

pub(super) fn format_date(date: Date) -> Option<String> {
    supported_year(date.year()).then(|| date.to_string())
}

pub(super) fn format_time(time: Time) -> String {
    let (hour, minute, second) = time.as_hms();
    format!("{hour:02}:{minute:02}:{second:02}")
}

pub(super) fn format_timestamp(stamp: PrimitiveDateTime) -> Option<String> {
    Some(format!(
        "{}T{}",
        format_date(stamp.date())?,
        format_time(stamp.time())
    ))
}

pub(super) fn format_timestamptz(stamp: OffsetDateTime) -> Option<String> {
    let stamp = stamp.to_offset(UtcOffset::UTC);
    let mut output = format_timestamp(PrimitiveDateTime::new(stamp.date(), stamp.time()))?;
    let micros = stamp.microsecond();
    if micros != 0 {
        if micros.is_multiple_of(1_000) {
            write!(output, ".{:03}", micros / 1_000).expect("writing to String cannot fail");
        } else {
            write!(output, ".{micros:06}").expect("writing to String cannot fail");
        }
    }
    output.push_str("+00:00");
    Some(output)
}
