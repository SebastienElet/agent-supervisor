use std::{cmp::Ordering, fmt, num::NonZeroU64, str::FromStr};

use serde::{Deserialize, Serialize};

use super::ValidationError;

const MAX_EXTERNAL_ID_BYTES: usize = 255;
const MAX_REPOSITORY_BYTES: usize = 255;
const MAX_ACTOR_ID_BYTES: usize = 128;
const MAX_TICKET_KEY_BYTES: usize = 255;
const MAX_TOKEN_BYTES: usize = 64;
const MAX_COORDINATOR_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Forge {
    Github,
    Bitbucket,
    Gitlab,
}

impl Forge {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Bitbucket => "bitbucket",
            Self::Gitlab => "gitlab",
        }
    }
}

impl fmt::Display for Forge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Forge {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "github" => Ok(Self::Github),
            "bitbucket" => Ok(Self::Bitbucket),
            "gitlab" => Ok(Self::Gitlab),
            _ => Err(ValidationError::InvalidField {
                field: "forge",
                reason: "must be one of github, bitbucket, gitlab",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tracker {
    GithubIssues,
    Linear,
    GitlabIssues,
}

impl Tracker {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GithubIssues => "github_issues",
            Self::Linear => "linear",
            Self::GitlabIssues => "gitlab_issues",
        }
    }
}

impl fmt::Display for Tracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Tracker {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "github_issues" => Ok(Self::GithubIssues),
            "linear" => Ok(Self::Linear),
            "gitlab_issues" => Ok(Self::GitlabIssues),
            _ => Err(ValidationError::InvalidField {
                field: "tracker",
                reason: "must be one of github_issues, linear, gitlab_issues",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterId {
    Github,
    Bitbucket,
    Gitlab,
    Linear,
}

impl AdapterId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Bitbucket => "bitbucket",
            Self::Gitlab => "gitlab",
            Self::Linear => "linear",
        }
    }

    #[must_use]
    pub const fn supports_forge(self, forge: Forge) -> bool {
        matches!(
            (self, forge),
            (Self::Github, Forge::Github)
                | (Self::Bitbucket, Forge::Bitbucket)
                | (Self::Gitlab, Forge::Gitlab)
        )
    }

    #[must_use]
    pub const fn supports_tracker(self, tracker: Tracker) -> bool {
        matches!(
            (self, tracker),
            (Self::Github, Tracker::GithubIssues)
                | (Self::Linear, Tracker::Linear)
                | (Self::Gitlab, Tracker::GitlabIssues)
        )
    }
}

impl fmt::Display for AdapterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepositoryId(String);

impl RepositoryId {
    /// Parses a canonical repository identifier (`owner/repo` or nested `group/sub/repo`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the repository slug is malformed.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_REPOSITORY_BYTES {
            return Err(ValidationError::InvalidField {
                field: "repository",
                reason: "must be between 1 and 255 bytes",
            });
        }
        let mut segment_count: usize = 0;
        for segment in value.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(ValidationError::InvalidField {
                    field: "repository",
                    reason: "segments must be non-empty and not `.` or `..`",
                });
            }
            if !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(ValidationError::InvalidField {
                    field: "repository",
                    reason: "segments may only contain ASCII letters, digits, `.`, `-`, `_`",
                });
            }
            segment_count = segment_count.saturating_add(1);
        }
        if segment_count < 2 {
            return Err(ValidationError::InvalidField {
                field: "repository",
                reason: "must include at least owner and repository separated by `/`",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RepositoryId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<RepositoryId> for String {
    fn from(value: RepositoryId) -> Self {
        value.0
    }
}

impl FromStr for RepositoryId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for RepositoryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PullRequestNumber(NonZeroU64);

impl PullRequestNumber {
    /// Creates a pull request number from a strictly positive integer.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `value` is `0`.
    pub fn new(value: u64) -> Result<Self, ValidationError> {
        NonZeroU64::new(value)
            .map(Self)
            .ok_or(ValidationError::InvalidField {
                field: "number",
                reason: "must be >= 1",
            })
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for PullRequestNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CommitSha(String);

impl CommitSha {
    /// Parses a full lowercase Git commit SHA (40 or 64 lowercase hex characters).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the SHA is not 40 or 64 lowercase hex characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if !matches!(value.len(), 40 | 64) {
            return Err(ValidationError::InvalidField {
                field: "head_sha",
                reason: "must be 40 (SHA-1) or 64 (SHA-256) lowercase hex characters",
            });
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(ValidationError::InvalidField {
                field: "head_sha",
                reason: "must contain only lowercase ASCII hex characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CommitSha {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CommitSha> for String {
    fn from(value: CommitSha) -> Self {
        value.0
    }
}

impl FromStr for CommitSha {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for CommitSha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ExternalId(String);

impl ExternalId {
    /// Parses an opaque external identifier safe for composite event IDs.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the value is empty, too long, or contains whitespace,
    /// control characters, or event-ID delimiters (`:`, `#`, `=`).
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_EXTERNAL_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "id",
                reason: "must be between 1 and 255 bytes",
            });
        }
        if value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':' | '#' | '='))
        {
            return Err(ValidationError::InvalidField {
                field: "id",
                reason: "must not contain whitespace, control characters, `:`, `#`, or `=`",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ExternalId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ExternalId> for String {
    fn from(value: ExternalId) -> Self {
        value.0
    }
}

impl FromStr for ExternalId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ExternalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ActorId(String);

impl ActorId {
    /// Parses a non-empty actor identifier without whitespace or control characters.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the identifier is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_ACTOR_ID_BYTES {
            return Err(ValidationError::InvalidField {
                field: "author",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::InvalidField {
                field: "author",
                reason: "must not contain whitespace or control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ActorId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ActorId> for String {
    fn from(value: ActorId) -> Self {
        value.0
    }
}

impl FromStr for ActorId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TicketKey(String);

impl TicketKey {
    /// Parses a readable ticket key (e.g. `ENG-482` or `owner/repo#3`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the key is empty, too long, or contains whitespace or
    /// control characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_TICKET_KEY_BYTES {
            return Err(ValidationError::InvalidField {
                field: "key",
                reason: "must be between 1 and 255 bytes",
            });
        }
        if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(ValidationError::InvalidField {
                field: "key",
                reason: "must not contain whitespace or control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TicketKey {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<TicketKey> for String {
    fn from(value: TicketKey) -> Self {
        value.0
    }
}

impl FromStr for TicketKey {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for TicketKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn validate_lowercase_token(value: &str, field: &'static str) -> Result<(), ValidationError> {
    if value.is_empty() || value.len() > MAX_TOKEN_BYTES {
        return Err(ValidationError::InvalidField {
            field,
            reason: "must be between 1 and 64 bytes",
        });
    }
    let Some(&first) = value.as_bytes().first() else {
        return Err(ValidationError::InvalidField {
            field,
            reason: "must not be empty",
        });
    };
    if !first.is_ascii_lowercase() {
        return Err(ValidationError::InvalidField {
            field,
            reason: "must start with a lowercase ASCII letter",
        });
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(ValidationError::InvalidField {
            field,
            reason: "may only contain lowercase ASCII letters, digits, `_`, and `-`",
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TicketState(String);

impl TicketState {
    /// Parses a canonical lowercase ticket state token (e.g. `open`, `in_progress`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the state token is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        validate_lowercase_token(&value, "state")?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TicketState {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<TicketState> for String {
    fn from(value: TicketState) -> Self {
        value.0
    }
}

impl FromStr for TicketState {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for TicketState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ErrorCode(String);

impl ErrorCode {
    /// Parses a canonical lowercase partial-error code (e.g. `graphql_partial`).
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the error code is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        validate_lowercase_token(&value, "code")?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ErrorCode {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ErrorCode> for String {
    fn from(value: ErrorCode) -> Self {
        value.0
    }
}

impl FromStr for ErrorCode {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CoordinatorId(String);

impl CoordinatorId {
    /// Parses a non-empty coordinator identifier without surrounding whitespace or control chars.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the coordinator identifier is invalid.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() || value.len() > MAX_COORDINATOR_BYTES {
            return Err(ValidationError::InvalidField {
                field: "coordinator",
                reason: "must be between 1 and 128 bytes",
            });
        }
        if value.trim() != value || value.chars().any(char::is_control) {
            return Err(ValidationError::InvalidField {
                field: "coordinator",
                reason: "must not contain leading/trailing whitespace or control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CoordinatorId {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CoordinatorId> for String {
    fn from(value: CoordinatorId) -> Self {
        value.0
    }
}

impl FromStr for CoordinatorId {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for CoordinatorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NonEmptyText(String);

impl NonEmptyText {
    /// Parses non-empty single-line text without surrounding whitespace or control characters.
    ///
    /// # Errors
    /// Returns [`ValidationError`] if the text is empty, padded with whitespace, or contains
    /// control characters.
    pub fn parse(raw: impl Into<String>) -> Result<Self, ValidationError> {
        let value = raw.into();
        if value.is_empty() {
            return Err(ValidationError::InvalidField {
                field: "text",
                reason: "must not be empty",
            });
        }
        if value.trim() != value {
            return Err(ValidationError::InvalidField {
                field: "text",
                reason: "must not have leading or trailing whitespace",
            });
        }
        if value.chars().any(char::is_control) {
            return Err(ValidationError::InvalidField {
                field: "text",
                reason: "must not contain control characters",
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NonEmptyText {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<NonEmptyText> for String {
    fn from(value: NonEmptyText) -> Self {
        value.0
    }
}

impl FromStr for NonEmptyText {
    type Err = ValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for NonEmptyText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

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
    pub(crate) const fn instant(&self) -> UtcInstant {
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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PullRequestKey {
    forge: Forge,
    repository: RepositoryId,
    number: PullRequestNumber,
}

impl PullRequestKey {
    #[must_use]
    pub const fn new(forge: Forge, repository: RepositoryId, number: PullRequestNumber) -> Self {
        Self {
            forge,
            repository,
            number,
        }
    }

    #[must_use]
    pub const fn forge(&self) -> Forge {
        self.forge
    }

    #[must_use]
    pub const fn repository(&self) -> &RepositoryId {
        &self.repository
    }

    #[must_use]
    pub const fn number(&self) -> PullRequestNumber {
        self.number
    }
}

impl fmt::Display for PullRequestKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}#{}", self.forge, self.repository, self.number)
    }
}
