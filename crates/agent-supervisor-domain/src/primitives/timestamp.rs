use std::{cmp::Ordering, fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use super::ValidationError;

const MONTH_DAYS: [u8; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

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
        let instant = parse_rfc3339_utc(&value).ok_or(ValidationError::InvalidField {
            field: "timestamp",
            reason: "must be a canonical RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.f{1..9}]Z`)",
        })?;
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

fn parse_two_digits(hi: u8, lo: u8) -> Option<u8> {
    hi.checked_sub(b'0')
        .filter(|&d| d <= 9)
        .zip(lo.checked_sub(b'0').filter(|&d| d <= 9))
        .map(|(d0, d1)| d0 * 10 + d1)
}

fn parse_digit_pairs<const N: usize>(pairs: [(u8, u8); N]) -> Option<[u8; N]> {
    let mut out = [0_u8; N];
    for (slot, (hi, lo)) in out.iter_mut().zip(pairs) {
        *slot = parse_two_digits(hi, lo)?;
    }
    Some(out)
}

const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u16, month: u8) -> Option<u8> {
    month
        .checked_sub(1)
        .and_then(|idx| MONTH_DAYS.get(usize::from(idx)))
        .map(|&base| base + u8::from(month == 2 && is_leap_year(year)))
}

fn parse_nanos(frac: &str) -> Option<u32> {
    let len = u32::try_from(frac.len())
        .ok()
        .filter(|&n| (1..=9).contains(&n))?;
    let digits = frac.bytes().try_fold(0_u32, |acc, b| {
        let digit = u32::from(b.checked_sub(b'0').filter(|&d| d <= 9)?);
        acc.checked_mul(10)?.checked_add(digit)
    })?;
    digits.checked_mul(10_u32.pow(9 - len))
}

fn parse_rfc3339_utc(value: &str) -> Option<UtcInstant> {
    let (date_part, time_and_frac) = value.strip_suffix('Z').and_then(|s| s.split_once('T'))?;
    let (time_part, frac_part) = time_and_frac
        .split_once('.')
        .map_or((time_and_frac, None), |(t, f)| (t, Some(f)));

    let Ok([y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1]) =
        <[u8; 10]>::try_from(date_part.as_bytes())
    else {
        return None;
    };
    let Ok([h0, h1, b':', mi0, mi1, b':', s0, s1]) = <[u8; 8]>::try_from(time_part.as_bytes())
    else {
        return None;
    };
    let [yy_hi, yy_lo, month, day, hour, minute, second] = parse_digit_pairs([
        (y0, y1),
        (y2, y3),
        (m0, m1),
        (d0, d1),
        (h0, h1),
        (mi0, mi1),
        (s0, s1),
    ])?;
    let year = u16::from(yy_hi) * 100 + u16::from(yy_lo);
    let max_day = days_in_month(year, month)?;
    if !(1..=max_day).contains(&day) || !matches!((hour, minute, second), (0..=23, 0..=59, 0..=59))
    {
        return None;
    }

    let nanos = frac_part.map_or(Some(0), parse_nanos)?;

    Some(UtcInstant {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
    })
}
