use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

pub const DEFAULT_DOCTOR_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckCategory {
    Environment,
    Config,
    Storage,
    Tools,
    Checkouts,
    Webhooks,
    Scheduler,
}

impl CheckCategory {
    pub const ALL: [Self; 7] = [
        Self::Environment,
        Self::Config,
        Self::Storage,
        Self::Tools,
        Self::Checkouts,
        Self::Webhooks,
        Self::Scheduler,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Environment => "Environment",
            Self::Config => "Configuration",
            Self::Storage => "Storage",
            Self::Tools => "Tools & Auth",
            Self::Checkouts => "Checkouts",
            Self::Webhooks => "Webhooks",
            Self::Scheduler => "Scheduler",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub category: CheckCategory,
    pub label: String,
    pub status: CheckStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

impl DoctorCheck {
    #[must_use]
    pub fn pass(
        id: impl Into<String>,
        category: CheckCategory,
        label: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            label: label.into(),
            status: CheckStatus::Pass,
            summary: summary.into(),
            remediation: None,
        }
    }

    #[must_use]
    pub fn warn(
        id: impl Into<String>,
        category: CheckCategory,
        label: impl Into<String>,
        summary: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            label: label.into(),
            status: CheckStatus::Warn,
            summary: summary.into(),
            remediation: Some(remediation.into()),
        }
    }

    #[must_use]
    pub fn fail(
        id: impl Into<String>,
        category: CheckCategory,
        label: impl Into<String>,
        summary: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            label: label.into(),
            status: CheckStatus::Fail,
            summary: summary.into(),
            remediation: Some(remediation.into()),
        }
    }

    #[must_use]
    pub fn skip(
        id: impl Into<String>,
        category: CheckCategory,
        label: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            label: label.into(),
            status: CheckStatus::Skip,
            summary: summary.into(),
            remediation: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorSummary {
    pub passed: usize,
    pub warnings: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl DoctorSummary {
    #[must_use]
    pub fn from_checks(checks: &[DoctorCheck]) -> Self {
        let mut summary = Self::default();
        for check in checks {
            match check.status {
                CheckStatus::Pass => summary.passed = summary.passed.saturating_add(1),
                CheckStatus::Warn => summary.warnings = summary.warnings.saturating_add(1),
                CheckStatus::Fail => summary.failed = summary.failed.saturating_add(1),
                CheckStatus::Skip => summary.skipped = summary.skipped.saturating_add(1),
            }
        }
        summary
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
    pub summary: DoctorSummary,
}

impl DoctorReport {
    #[must_use]
    pub fn from_checks(checks: Vec<DoctorCheck>) -> Self {
        let summary = DoctorSummary::from_checks(&checks);
        Self {
            ok: summary.failed == 0,
            checks,
            summary,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorOptions {
    pub config_dir: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            config_dir: None,
            config_file: None,
            state_dir: None,
            timeout: DEFAULT_DOCTOR_TIMEOUT,
        }
    }
}
