//! Paths under the data root (docs/design.md, "Storage layout on disk").

use std::path::{Path, PathBuf};

/// Path computation for the on-disk layout. No I/O.
#[derive(Clone, Debug)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Layout { root: root.into() }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// `<root>/state` (supervisor state: the current-experiment pointer).
    pub fn root_state_dir(&self) -> PathBuf {
        self.root.join("state")
    }
    pub fn current_pointer(&self) -> PathBuf {
        self.root_state_dir().join("current_experiment.json")
    }
    pub fn experiments_dir(&self) -> PathBuf {
        self.root.join("experiments")
    }
    pub fn experiment_dir(&self, folder: &str) -> PathBuf {
        self.experiments_dir().join(folder)
    }
    /// `experiments/<folder>/scripts`: the experiment's copy of the script
    /// library, made at its creation.
    pub fn scripts_dir(&self, folder: &str) -> PathBuf {
        chibio_store_read::scripts_dir(&self.experiment_dir(folder))
    }
    pub fn export_dir(&self, folder: &str) -> PathBuf {
        self.experiment_dir(folder).join("export")
    }
}
