use std::error::Error;

pub use crate::{temp::TempDir, webhook_server::LocalWebhookServer};

pub type TestResult = Result<(), Box<dyn Error>>;
