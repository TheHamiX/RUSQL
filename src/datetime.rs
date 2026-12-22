//! SQLite-style date and time scalar functions, implemented with a
//! millisecond Unix timeline and a proleptic Gregorian calendar.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};
use crate::value::Value;

const MS_SECOND: i64 = 1_000;
const MS_MINUTE: i64 = 60 * MS_SECOND;
const MS_HOUR: i64 = 60 * MS_MINUTE;
const MS_DAY: i64 = 24 * MS_HOUR;
const UNIX_EPOCH_JD: f64 = 2_440_587.5;

pub(crate) fn is_datetime_function(name: &str) -> bool {
    matches!(
        name,
        "date" | "time" | "datetime" | "julianday" | "unixepoch" | "strftime" | "timediff"
    )
}

#[derive(Clone, Copy)]
enum TimeValue {
    DateTime(i64),
    Number(f64),
}

pub(crate) fn eval(name: &str, args: &[Value]) -> Result<Value> {
    if name == "timediff" {
        return timediff(args);
    }
    date_like(name, args)
}

fn date_like(name: &str, args: &[Value]) -> Result<Value> {
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let (format, rest) = if name == "strftime" {
        let format = match &args[0] {
            Value::Text(s) => s.clone(),
            Value::Blob(_) => return Ok(Value::Null),
            other => other.to_text(),
        };
        (Some(format), &args[1..])
    } else {
        (None, args)
    };

    let (mut dt, modifiers): (Option<i64>, &[Value]) = match rest.first() {
        None => (Some(now_ms()), &[]),
        Some(value) if is_subsec_first(value) => (Some(now_ms()), rest),
        Some(value) => match parse_time_value(value) {
            Some(TimeValue::DateTime(ms)) => (Some(ms), &rest[1..]),
            Some(TimeValue::Number(_)) => (None, &rest[1..]),
            None => return Ok(Value::Null),
        },
    };
    let mut raw = match rest.first() {
        Some(value) if !is_subsec_first(value) => match parse_time_value(value) {
            Some(TimeValue::Number(n)) => Some(n),
            _ => None,
        },
        _ => None,
    };
    let mut subsec = false;

    for (index, modifier) in modifiers.iter().enumerate() {
        let owned;
        let text = match modifier {
            Value::Null => return Ok(Value::Null),
            Value::Text(s) => s.as_str(),
            Value::Blob(_) => return Ok(Value::Null),
            other => {
                owned = other.to_text();
                owned.as_str()
            }
        };
        if let Some(number) = raw.take() {
            dt = match text {
                "unixepoch" => seconds_to_ms(number),
                "julianday" => julian_to_ms(number),
                "auto" => auto_to_ms(number),
                _ => julian_to_ms(number),
            };
            if dt.is_none() {
                return Ok(Value::Null);
            }
            if matches!(text, "unixepoch" | "julianday" | "auto") {
                continue;
            }
        }
        let Some(current) = dt else {
            return Ok(Value::Null);
        };
        let next = modifiers.get(index + 1).and_then(modifier_text);
        let floor = next == Some("floor");
        dt = apply_modifier(text, floor, current, &mut subsec);
        if dt.is_none() {
            return Ok(Value::Null);
        }
    }
    if let Some(number) = raw {
        dt = julian_to_ms(number);
    }
    let Some(dt) = dt else {
        return Ok(Value::Null);
    };

    match name {
        "date" => Ok(format_date(dt).map_or(Value::Null, Value::Text)),
        "time" => Ok(format_time(dt, subsec).map_or(Value::Null, Value::Text)),
        "datetime" => Ok(format_datetime(dt, subsec).map_or(Value::Null, Value::Text)),
        "julianday" => Ok(Value::Real(ms_to_julian(dt))),
        "unixepoch" => Ok(if subsec {
            Value::Real(dt as f64 / MS_SECOND as f64)
        } else {
            Value::Integer(dt.div_euclid(MS_SECOND))
        }),
        "strftime" => Ok(format
            .as_deref()
            .and_then(|format| strftime(format, dt, subsec))
            .map_or(Value::Null, Value::Text)),
        _ => Err(Error::new(format!("unknown date/time function: {name}"))),
    }
}

fn modifier_text(value: &Value) -> Option<&str> {
    match value {
        Value::Text(s) => Some(s.as_str()),
        _ => None,
    }
}

fn is_subsec_first(value: &Value) -> bool {
    matches!(value, Value::Text(s) if s == "subsec" || s == "subsecond")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_time_value(value: &Value) -> Option<TimeValue> {
    match value {
        Value::Null => None,
        Value::Boolean(flag) => Some(TimeValue::Number(if *flag { 1.0 } else { 0.0 })),
        Value::Integer(number) => Some(TimeValue::Number(*number as f64)),
        Value::Real(number) if number.is_finite() => Some(TimeValue::Number(*number)),
        Value::Real(_) => None,
        Value::Text(text) => {
            if text.eq_ignore_ascii_case("now") {
                Some(TimeValue::DateTime(now_ms()))
            } else {
                parse_iso(text).map(TimeValue::DateTime)
            }
        }
        Value::Blob(_) => None,
    }
}

fn julian_to_ms(julian: f64) -> Option<i64> {
    if !julian.is_finite() {
        return None;
    }
    let millis = (julian - UNIX_EPOCH_JD) * MS_DAY as f64;
    if !millis.is_finite() || millis < i64::MIN as f64 || millis > i64::MAX as f64 {
        None
    } else {
        Some(millis.round() as i64)
    }
}

fn seconds_to_ms(seconds: f64) -> Option<i64> {
    let millis = seconds * MS_SECOND as f64;
    if !millis.is_finite() || millis < i64::MIN as f64 || millis > i64::MAX as f64 {
        None
    } else {
        Some(millis.round() as i64)
    }
}

fn auto_to_ms(number: f64) -> Option<i64> {
    if (0.0..5_373_484.5).contains(&number) {
        julian_to_ms(number)
    } else if (-210_866_760_000.0..=253_402_300_799.0).contains(&number) {
        seconds_to_ms(number)
    } else {
        None
    }
}

fn ms_to_julian(millis: i64) -> f64 {
    UNIX_EPOCH_JD + millis as f64 / MS_DAY as f64
}

fn parse_iso(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() >= 10
        && digits(&bytes[0..4])
        && bytes[4] == b'-'
        && digits(&bytes[5..7])
        && bytes[7] == b'-'
        && digits(&bytes[8..10])
    {
        let year = number(&bytes[0..4]) as i64;
        let month = number(&bytes[5..7]) as i64;
        let day = number(&bytes[8..10]) as i64;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        if bytes.len() == 10 {
            return days_from_civil(year, month, day).checked_mul(MS_DAY);
        }
        if !matches!(bytes[10], b' ' | b'T' | b't') {
            return None;
        }
        let (time, zone) = parse_time_part(&text[11..])?;
        return days_from_civil(year, month, day)
            .checked_mul(MS_DAY)?
            .checked_add(time)?
            .checked_sub(zone);
    }
    // HH:MM[:SS[.SSS]] with a 2000-01-01 date.
    let (time, zone) = parse_time_part(text)?;
    days_from_civil(2000, 1, 1)
        .checked_mul(MS_DAY)?
        .checked_add(time)?
        .checked_sub(zone)
}

/// Parse `HH:MM[:SS[.FFF]]` with an optional trailing `Z` or `±HH:MM` zone.
/// Returns (milliseconds into the day, zone offset in milliseconds).
fn parse_time_part(text: &str) -> Option<(i64, i64)> {
    let bytes = text.as_bytes();
    if bytes.len() < 5 || !digits(&bytes[0..2]) || bytes[2] != b':' || !digits(&bytes[3..5]) {
        return None;
    }
    let hour = number(&bytes[0..2]) as i64;
    let minute = number(&bytes[3..5]) as i64;
    if hour > 24 || minute > 59 {
        return None;
    }
    let mut index = 5;
    let mut second = 0i64;
    let mut millis = 0i64;
    if bytes.get(index) == Some(&b':') {
        if bytes.len() < index + 3 || !digits(&bytes[index + 1..index + 3]) {
            return None;
        }
        second = number(&bytes[index + 1..index + 3]) as i64;
        index += 3;
        if second > 59 {
            return None;
        }
        if bytes.get(index) == Some(&b'.') {
            index += 1;
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if index == start {
                return None;
            }
            millis = fraction_ms(&bytes[start..index])?;
        }
    }
    let zone = if index == bytes.len()
        || (index + 1 == bytes.len() && matches!(bytes[index], b'Z' | b'z'))
    {
        0
    } else if matches!(bytes[index], b'+' | b'-') {
        let sign = if bytes[index] == b'+' { 1i64 } else { -1i64 };
        index += 1;
        if index + 5 > bytes.len()
            || !digits(&bytes[index..index + 2])
            || bytes[index + 2] != b':'
            || !digits(&bytes[index + 3..index + 5])
            || index + 5 != bytes.len()
        {
            return None;
        }
        let hours = number(&bytes[index..index + 2]) as i64;
        let minutes = number(&bytes[index + 3..index + 5]) as i64;
        if hours > 23 || minutes > 59 {
            return None;
        }
        sign * (hours * MS_HOUR + minutes * MS_MINUTE)
    } else {
        return None;
    };
    let time = hour
        .checked_mul(MS_HOUR)?
        .checked_add(minute.checked_mul(MS_MINUTE)?)?
        .checked_add(second.checked_mul(MS_SECOND)?)?
        .checked_add(millis)?;
    Some((time, zone))
}

fn fraction_ms(digits: &[u8]) -> Option<i64> {
    let mut value = 0i64;
    for index in 0..3 {
        value = value * 10 + digits.get(index).map_or(0, |byte| (*byte - b'0') as i64);
    }
    Some(value)
}

fn digits(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|byte| byte.is_ascii_digit())
}

fn number(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0u32, |value, byte| value * 10 + (*byte - b'0') as u32)
}

fn apply_modifier(text: &str, floor: bool, millis: i64, subsec: &mut bool) -> Option<i64> {
    match text {
        "subsec" | "subsecond" => {
            *subsec = true;
            Some(millis)
        }
        "localtime" | "utc" => Some(millis),
        "floor" | "ceiling" => Some(millis),
        "julianday" => None,
        "auto" | "unixepoch" => Some(millis),
        "start of month" => with_date(millis, |year, month, _| (year, month, 1))
            .and_then(|day| day.checked_mul(MS_DAY)),
        "start of year" => {
            with_date(millis, |year, _, _| (year, 1, 1)).and_then(|day| day.checked_mul(MS_DAY))
        }
        "start of day" => Some(millis.div_euclid(MS_DAY) * MS_DAY),
        "end of month" => with_date(millis, |year, month, _| {
            (year, month, days_in_month(year, month))
        })
        .and_then(|day| day.checked_mul(MS_DAY)?.checked_add(MS_DAY - 1)),
        "end of year" => with_date(millis, |year, _, _| (year, 12, 31))
            .and_then(|day| day.checked_mul(MS_DAY)?.checked_add(MS_DAY - 1)),
        "end of day" => Some(millis.div_euclid(MS_DAY) * MS_DAY + MS_DAY - 1),
        _ => {
            if let Some(weekday) = text.strip_prefix("weekday ") {
                return apply_weekday(millis, weekday);
            }
            if let Some((value, unit)) = parse_unit(text) {
                return match unit {
                    Unit::Months => shift_months(millis, value, floor),
                    Unit::Years => value
                        .checked_mul(12)
                        .and_then(|months| shift_months(millis, months, floor)),
                    Unit::Days | Unit::Hours | Unit::Minutes | Unit::Seconds => {
                        shift_millis(millis, value)
                    }
                };
            }
            if let Some(delta) = parse_time_shift(text) {
                return millis.checked_add(delta);
            }
            if let Some((years, months, days, time)) = parse_datetime_shift(text) {
                let total_months = years.checked_mul(12)?.checked_add(months)?;
                let shifted = shift_months(millis, total_months, floor)?;
                let day_shift = days.checked_mul(MS_DAY)?;
                return shifted.checked_add(day_shift)?.checked_add(time);
            }
            None
        }
    }
}

fn with_date<F: FnOnce(i64, i64, i64) -> (i64, i64, i64)>(millis: i64, f: F) -> Option<i64> {
    let (year, month, day) = civil_from_days(millis.div_euclid(MS_DAY));
    let (year, month, day) = f(year, month, day);
    Some(days_from_civil(year, month, day))
}

#[derive(Clone, Copy)]
enum Unit {
    Days,
    Hours,
    Minutes,
    Seconds,
    Months,
    Years,
}

fn parse_unit(text: &str) -> Option<(i64, Unit)> {
    let (number, unit) = text.split_once(' ')?;
    if unit.contains(' ') {
        return None;
    }
    let value = number.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }
    let unit = match unit {
        "day" | "days" => Unit::Days,
        "hour" | "hours" => Unit::Hours,
        "minute" | "minutes" => Unit::Minutes,
        "second" | "seconds" => Unit::Seconds,
        "month" | "months" => Unit::Months,
        "year" | "years" => Unit::Years,
        _ => return None,
    };
    let value = if matches!(unit, Unit::Months | Unit::Years) {
        if value < i64::MIN as f64 || value > i64::MAX as f64 {
            return None;
        }
        value.trunc() as i64
    } else {
        let scaled = value
            * match unit {
                Unit::Days => MS_DAY as f64,
                Unit::Hours => MS_HOUR as f64,
                Unit::Minutes => MS_MINUTE as f64,
                Unit::Seconds => MS_SECOND as f64,
                Unit::Months | Unit::Years => unreachable!(),
            };
        if !scaled.is_finite() || scaled < i64::MIN as f64 || scaled > i64::MAX as f64 {
            return None;
        }
        scaled.round() as i64
    };
    Some((value, unit))
}

fn shift_millis(millis: i64, value: i64) -> Option<i64> {
    millis.checked_add(value)
}

fn shift_months(millis: i64, months: i64, floor: bool) -> Option<i64> {
    let (year, month, day) = civil_from_days(millis.div_euclid(MS_DAY));
    let time = millis.rem_euclid(MS_DAY);
    let total = year
        .checked_mul(12)?
        .checked_add(month - 1)?
        .checked_add(months)?;
    let year = total.div_euclid(12);
    let month = total.rem_euclid(12) + 1;
    if !(0..=9999).contains(&year) {
        return None;
    }
    let last = days_in_month(year, month);
    if day > last && floor {
        return days_from_civil(year, month, last)
            .checked_mul(MS_DAY)?
            .checked_add(time);
    }
    let days = days_from_civil(year, month, day);
    days.checked_mul(MS_DAY)?.checked_add(time)
}

fn apply_weekday(millis: i64, text: &str) -> Option<i64> {
    let (negative, number) = if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (false, rest)
    } else {
        (false, text)
    };
    let target = number.parse::<i64>().ok()?;
    if !(0..=6).contains(&target) {
        return None;
    }
    let days = millis.div_euclid(MS_DAY);
    let time = millis.rem_euclid(MS_DAY);
    let current = weekday_sunday0(days);
    let delta = if negative {
        -((current - target).rem_euclid(7))
    } else {
        (target - current).rem_euclid(7)
    };
    days.checked_add(delta)?
        .checked_mul(MS_DAY)?
        .checked_add(time)
}

fn parse_time_shift(text: &str) -> Option<i64> {
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'+') => (1i64, &text[1..]),
        Some(b'-') => (-1i64, &text[1..]),
        _ => (1i64, text),
    };
    let (time, zone) = parse_time_part(rest)?;
    if zone != 0 || time >= MS_DAY {
        return None;
    }
    time.checked_mul(sign)
}

/// Parse `±YYYY-MM-DD[ HH:MM[:SS[.FFF]]]` into signed calendar and time parts.
fn parse_datetime_shift(text: &str) -> Option<(i64, i64, i64, i64)> {
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'+') => (1i64, &text[1..]),
        Some(b'-') => (-1i64, &text[1..]),
        _ => return None,
    };
    let (date, time) = match rest.split_once(' ') {
        Some((date, time)) => (date, Some(time)),
        None => (rest, None),
    };
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || !digits(&bytes[0..4])
        || bytes[4] != b'-'
        || !digits(&bytes[5..7])
        || bytes[7] != b'-'
        || !digits(&bytes[8..10])
    {
        return None;
    }
    let year = number(&bytes[0..4]) as i64;
    let month = number(&bytes[5..7]) as i64;
    let day = number(&bytes[8..10]) as i64;
    if !(0..=12).contains(&month) || !(0..=31).contains(&day) {
        return None;
    }
    let time = match time {
        Some(time) => parse_time_part(time)?.0,
        None => 0,
    };
    Some((sign * year, sign * month, sign * day, sign * time))
}

fn timediff(args: &[Value]) -> Result<Value> {
    if args.len() != 2 || args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let first = match parse_time_value(&args[0]) {
        Some(TimeValue::DateTime(ms)) => ms,
        Some(TimeValue::Number(number)) => match julian_to_ms(number) {
            Some(ms) => ms,
            None => return Ok(Value::Null),
        },
        None => return Ok(Value::Null),
    };
    let second = match parse_time_value(&args[1]) {
        Some(TimeValue::DateTime(ms)) => ms,
        Some(TimeValue::Number(number)) => match julian_to_ms(number) {
            Some(ms) => ms,
            None => return Ok(Value::Null),
        },
        None => return Ok(Value::Null),
    };
    Ok(Value::Text(format_timediff(first, second)))
}

fn format_timediff(a: i64, b: i64) -> String {
    let (sign, months, remaining) = if a >= b {
        let (ay, am, _) = civil_from_days(a.div_euclid(MS_DAY));
        let (by, bm, _) = civil_from_days(b.div_euclid(MS_DAY));
        let mut months = (ay - by) * 12 + (am - bm);
        let mut shifted = shift_months(b, months, false).unwrap_or(b);
        while shifted > a && months > 0 {
            months -= 1;
            shifted = shift_months(b, months, false).unwrap_or(b);
        }
        ('+', months, a.saturating_sub(shifted))
    } else {
        let (ay, am, _) = civil_from_days(a.div_euclid(MS_DAY));
        let (by, bm, _) = civil_from_days(b.div_euclid(MS_DAY));
        let mut months = (by - ay) * 12 + (bm - am);
        let mut shifted = shift_months(b, -months, false).unwrap_or(b);
        while shifted < a && months > 0 {
            months -= 1;
            shifted = shift_months(b, -months, false).unwrap_or(b);
        }
        ('-', months, shifted.saturating_sub(a))
    };
    let days = remaining / MS_DAY;
    let clock = remaining % MS_DAY;
    let hours = clock / MS_HOUR;
    let minutes = (clock % MS_HOUR) / MS_MINUTE;
    let seconds = (clock % MS_MINUTE) / MS_SECOND;
    let millis = clock % MS_SECOND;
    format!(
        "{sign}{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        months / 12,
        months % 12,
        days,
        hours,
        minutes,
        seconds,
        millis
    )
}

fn format_date(millis: i64) -> Option<String> {
    let (year, month, day) = civil_from_days(millis.div_euclid(MS_DAY));
    if !(0..=9999).contains(&year) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn format_time(millis: i64, subsec: bool) -> Option<String> {
    if !(0..=9999).contains(&civil_from_days(millis.div_euclid(MS_DAY)).0) {
        return None;
    }
    let clock = millis.rem_euclid(MS_DAY);
    let hour = clock / MS_HOUR;
    let minute = (clock % MS_HOUR) / MS_MINUTE;
    let second = (clock % MS_MINUTE) / MS_SECOND;
    let millis = clock % MS_SECOND;
    Some(if subsec {
        format!("{hour:02}:{minute:02}:{second:02}.{millis:03}")
    } else {
        format!("{hour:02}:{minute:02}:{second:02}")
    })
}

fn format_datetime(millis: i64, subsec: bool) -> Option<String> {
    let (year, month, day) = civil_from_days(millis.div_euclid(MS_DAY));
    if !(0..=9999).contains(&year) {
        return None;
    }
    let clock = millis.rem_euclid(MS_DAY);
    let hour = clock / MS_HOUR;
    let minute = (clock % MS_HOUR) / MS_MINUTE;
    let second = (clock % MS_MINUTE) / MS_SECOND;
    let millis = clock % MS_SECOND;
    Some(if subsec {
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03}")
    } else {
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
    })
}

fn strftime(format: &str, millis: i64, subsec: bool) -> Option<String> {
    let (year, month, day) = civil_from_days(millis.div_euclid(MS_DAY));
    if !(0..=9999).contains(&year) {
        return None;
    }
    let clock = millis.rem_euclid(MS_DAY);
    let hour = clock / MS_HOUR;
    let minute = (clock % MS_HOUR) / MS_MINUTE;
    let second = (clock % MS_MINUTE) / MS_SECOND;
    let millis_part = clock % MS_SECOND;
    let weekday = weekday_sunday0(millis.div_euclid(MS_DAY));
    let day_of_year = millis.div_euclid(MS_DAY) - days_from_civil(year, 1, 1) + 1;
    let (iso_year, iso_week) = iso_week(millis.div_euclid(MS_DAY));
    let hour12 = {
        let value = hour % 12;
        if value == 0 {
            12
        } else {
            value
        }
    };

    let mut out = String::new();
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let specifier = chars.next()?;
        match specifier {
            'd' => out.push_str(&format!("{day:02}")),
            'e' => out.push_str(&format!("{day}")),
            'f' => out.push_str(&format!("{second:02}.{millis_part:03}")),
            'F' => out.push_str(&format!("{year:04}-{month:02}-{day:02}")),
            'G' => out.push_str(&format!("{iso_year:04}")),
            'g' => out.push_str(&format!("{:02}", iso_year.rem_euclid(100))),
            'H' => out.push_str(&format!("{hour:02}")),
            'I' => out.push_str(&format!("{hour12:02}")),
            'j' => out.push_str(&format!("{day_of_year:03}")),
            'J' => out.push_str(&format_julian(ms_to_julian(millis))),
            'k' => out.push_str(&format!("{hour}")),
            'l' => out.push_str(&format!("{hour12}")),
            'm' => out.push_str(&format!("{month:02}")),
            'M' => out.push_str(&format!("{minute:02}")),
            'p' => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            'P' => out.push_str(if hour < 12 { "am" } else { "pm" }),
            'R' => out.push_str(&format!("{hour:02}:{minute:02}")),
            's' => {
                if subsec {
                    out.push_str(&format!(
                        "{}.{:03}",
                        millis.div_euclid(MS_SECOND),
                        millis_part
                    ));
                } else {
                    out.push_str(&millis.div_euclid(MS_SECOND).to_string());
                }
            }
            'S' => out.push_str(&format!("{second:02}")),
            'T' => out.push_str(&format!("{hour:02}:{minute:02}:{second:02}")),
            'U' => out.push_str(&format!(
                "{:02}",
                week_of_year(year, day_of_year, weekday, 0)?
            )),
            'u' => out.push_str(&format!("{}", weekday_monday1(weekday))),
            'V' => out.push_str(&format!("{iso_week:02}")),
            'w' => out.push_str(&format!("{weekday}")),
            'W' => out.push_str(&format!(
                "{:02}",
                week_of_year(year, day_of_year, weekday, 1)?
            )),
            'Y' => out.push_str(&format!("{year:04}")),
            '%' => out.push('%'),
            _ => return None,
        }
    }
    Some(out)
}

fn format_julian(julian: f64) -> String {
    if julian.fract() == 0.0 {
        format!("{julian:.1}")
    } else {
        let mut text = format!("{julian:.10}");
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.push('0');
        }
        text
    }
}

fn week_of_year(year: i64, day_of_year: i64, _weekday: i64, first_weekday: i64) -> Option<i64> {
    let jan1 = days_from_civil(year, 1, 1);
    let jan1_weekday = weekday_sunday0(jan1);
    let offset = (first_weekday - jan1_weekday).rem_euclid(7);
    let first = 1 + offset;
    if day_of_year < first {
        Some(0)
    } else {
        Some(1 + (day_of_year - first) / 7)
    }
}

fn weekday_sunday0(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

fn weekday_monday1(weekday: i64) -> i64 {
    if weekday == 0 {
        7
    } else {
        weekday
    }
}

fn iso_week(days: i64) -> (i64, i64) {
    let weekday = weekday_monday1(weekday_sunday0(days));
    let thursday = days + (4 - weekday);
    let (year, _, _) = civil_from_days(thursday);
    let jan4 = days_from_civil(year, 1, 4);
    let jan4_weekday = weekday_monday1(weekday_sunday0(jan4));
    let week1_monday = jan4 - (jan4_weekday - 1);
    (year, (thursday - week1_monday) / 7 + 1)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn leap_year(year: i64) -> bool {
    year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
}

/// Days since 1970-01-01 for a proleptic Gregorian date, normalizing
/// overflow days within the target month (day 31 of February becomes March).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 }.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Inverse of `days_from_civil`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 }.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + if month <= 2 { 1 } else { 0 }, month, day)
}
