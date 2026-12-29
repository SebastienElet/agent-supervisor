use std::{
    error::Error,
    path::{Path, PathBuf},
};

use agent_supervisor_store::store::{RunMode, StateStore};

use crate::temp::TempDir;

pub struct TempRoot {
    dir: TempDir,
}

impl TempRoot {
    pub fn new(suite: &str, label: &str) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            dir: TempDir::new(&format!("{suite}-{label}"))?,
        })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn join(&self, segment: impl AsRef<Path>) -> PathBuf {
        self.dir.join(segment)
    }

    pub fn store(&self, mode: RunMode) -> StateStore {
        StateStore::new(self.dir.path(), mode)
    }
}
