use std::{
    error::Error,
    path::{Path, PathBuf},
};

use agent_supervisor_store::store::{RunMode, StateStore};

use crate::temp::TempDir;

pub(crate) struct TempRoot {
    dir: TempDir,
}

impl TempRoot {
    pub(crate) fn new(suite: &str, label: &str) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            dir: TempDir::new(&format!("{suite}-{label}"))?,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn join(&self, segment: impl AsRef<Path>) -> PathBuf {
        self.dir.join(segment)
    }

    pub(crate) fn store(&self, mode: RunMode) -> StateStore {
        StateStore::new(self.dir.path(), mode)
    }
}
