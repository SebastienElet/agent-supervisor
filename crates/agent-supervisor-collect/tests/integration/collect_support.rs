use std::{
    error::Error,
    path::{Path, PathBuf},
};

use crate::{support, temp};

pub struct TempDir(temp::TempDir);

impl TempDir {
    pub fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        Ok(Self(temp::TempDir::new(&format!("collect-{prefix}"))?))
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }

    pub fn script(&self, name: &str, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.0.join(name);
        support::write_executable(&path, &format!("#!/bin/sh\n{body}\n"))?;
        Ok(path)
    }
}
