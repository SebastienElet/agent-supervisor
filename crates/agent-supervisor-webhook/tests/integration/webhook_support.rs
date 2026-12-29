use std::error::Error;

pub(crate) use crate::{temp::TempDir, webhook_server::LocalWebhookServer};

pub(crate) type TestResult = Result<(), Box<dyn Error>>;
