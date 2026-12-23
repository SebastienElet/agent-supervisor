use super::ValidationError;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UtcInstant {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
    nanos: u32,
}

impl UtcInstant {
    pub(super) const fn components(self) -> (u16, u8, u8, u8, u8, u8, u32) {
        (
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
            self.nanos,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Timestamp {
    raw: String,
    instant: UtcInstant,
}

impl Timestamp {
    /// Parses a canonical RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.f{1..9}]Z`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the timestamp is not a valid canonical UTC RFC 3339 string.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        let instant = parse_rfc3339_utc(&value)?;
        Ok(Self {
            raw: value,
            instant,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    #[must_use]
    pub const fn instant(&self) -> UtcInstant {
        self.instant
    }
}

impl Ord for Timestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.instant
            .cmp(&other.instant)
            .then_with(|| self.raw.cmp(&other.raw))
    }
}

impl PartialOrd for Timestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl TryFrom<String> for Timestamp {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<Timestamp> for String {
    fn from(value: Timestamp) -> Self {
        value.raw
    }
}

impl FromStr for Timestamp {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

fn parse_fixed_digits<const N: usize>(bytes: &[u8]) -> Option<u32> {
    if bytes.len() != N {
        return None;
    }
    let mut acc: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(acc)
}

const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_rfc3339_utc(value: &str) -> Result<UtcInstant, ValidationError> {
    let invalid = || ValidationError::InvalidField {
        field: "timestamp",
        reason: "must be a canonical RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.f{1..9}]Z`)",
    };

    let without_z = value.strip_suffix('Z').ok_or_else(invalid)?;
    let (date_part, time_and_frac) = without_z.split_once('T').ok_or_else(invalid)?;
    let (time_part, frac_part) = match time_and_frac.split_once('.') {
        Some((t, f)) => (t, Some(f)),
        None => (time_and_frac, None),
    };

    let date_bytes = date_part.as_bytes();
    if date_bytes.len() != 10
        || date_bytes.get(4) != Some(&b'-')
        || date_bytes.get(7) != Some(&b'-')
    {
        return Err(invalid());
    }
    let year = u16::try_from(
        parse_fixed_digits::<4>(date_bytes.get(0..4).ok_or_else(invalid)?).ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    let month = u8::try_from(
        parse_fixed_digits::<2>(date_bytes.get(5..7).ok_or_else(invalid)?).ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    let day = u8::try_from(
        parse_fixed_digits::<2>(date_bytes.get(8..10).ok_or_else(invalid)?).ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;

    if !(1..=12).contains(&month) {
        return Err(invalid());
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err(invalid());
    }

    let time_bytes = time_part.as_bytes();
    if time_bytes.len() != 8 || time_bytes.get(2) != Some(&b':') || time_bytes.get(5) != Some(&b':')
    {
        return Err(invalid());
    }
    let hour = u8::try_from(
        parse_fixed_digits::<2>(time_bytes.get(0..2).ok_or_else(invalid)?).ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    let minute = u8::try_from(
        parse_fixed_digits::<2>(time_bytes.get(3..5).ok_or_else(invalid)?).ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    let second = u8::try_from(
        parse_fixed_digits::<2>(time_bytes.get(6..8).ok_or_else(invalid)?).ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;

    if hour > 23 || minute > 59 || second > 59 {
        return Err(invalid());
    }

    let nanos = match frac_part {
        None => 0,
        Some(frac) => {
            if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            let mut acc: u32 = 0;
            for b in frac.bytes() {
                acc = acc
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(u32::from(b - b'0')))
                    .ok_or_else(invalid)?;
            }
            for _ in frac.len()..9 {
                acc = acc.checked_mul(10).ok_or_else(invalid)?;
            }
            acc
        }
    };

    Ok(UtcInstant {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
    })
}
