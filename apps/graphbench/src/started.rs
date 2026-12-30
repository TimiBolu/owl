//! Servers started by the scripts in `servers/`.

use anyhow::{ensure, Result};
use std::path::Path;
use std::process::{Command, Stdio};

/// A server started by its script, stopped when this is dropped.
pub struct Started(&'static str);

impl Started {
    fn script(name: &str, arguments: &[&str]) -> Result<()> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("servers").join(format!("{name}.sh"));
        let status = Command::new(&path).args(arguments).stdout(Stdio::null()).status()?;
        ensure!(status.success(), "{} {arguments:?} failed", path.display());
        Ok(())
    }

    pub fn new(name: &'static str, setting: &[&str]) -> Result<Self> {
        Self::script(name, &[&["start"], setting].concat())?;
        Ok(Self(name))
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Err(error) = Self::script(self.0, &["stop"]) {
            eprintln!("{error}");
        }
    }
}
