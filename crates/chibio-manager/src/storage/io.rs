//! Filesystem primitives with crash injection.
//!
//! Every mutating step of the storage protocols (create a
//! directory, write a file, `fsync` a file, rename, `fsync` a directory,
//! delete) goes through [`Io`] and counts as one *step*. A test can run a
//! protocol once to count its steps, then re-run it with
//! [`Io::crash_after`]`(k)` for every `k`: steps `0..k` happen, step `k` and
//! everything later fail with [`StorageError::Injected`], as if the process
//! was killed there.
//!
//! The simulated crash is a *power loss*: files that were written but not yet
//! `fsync`ed are cut to half their length (a crash during a write, or a
//! rename of a file that was never synced, therefore leaves a torn file). This
//! catches protocols that rename before they sync. Lost *directory* entries
//! (an un-synced rename not reaching the disk) are not modelled.
//!
//! In production `Io::new()` never fails artificially; the step counter costs
//! one atomic increment.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::{Result, StorageError, io_err};

#[derive(Debug)]
struct Inner {
    steps: AtomicU64,
    crash_at: AtomicU64,
    crashed: AtomicBool,
    unsynced: Mutex<Vec<PathBuf>>,
}

/// Cloneable handle; clones share the step counter and crash state.
#[derive(Clone, Debug)]
pub struct Io {
    inner: Arc<Inner>,
}

impl Default for Io {
    fn default() -> Self {
        Io::new()
    }
}

impl Io {
    pub fn new() -> Io {
        Io::with_crash_at(u64::MAX)
    }

    /// Crash at step `k` (0-based): steps `0..k` succeed.
    pub fn crash_after(k: u64) -> Io {
        Io::with_crash_at(k)
    }

    fn with_crash_at(k: u64) -> Io {
        Io {
            inner: Arc::new(Inner {
                steps: AtomicU64::new(0),
                crash_at: AtomicU64::new(k),
                crashed: AtomicBool::new(false),
                unsynced: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Steps executed so far (including the crashing one).
    pub fn steps(&self) -> u64 {
        self.inner.steps.load(Ordering::SeqCst)
    }

    /// Whether an injected crash has happened.
    pub fn has_crashed(&self) -> bool {
        self.inner.crashed.load(Ordering::SeqCst)
    }

    /// Counts a step. `Ok(false)` = go ahead, `Ok(true)` = this step is the
    /// crash, `Err` = already crashed.
    fn step(&self) -> Result<bool> {
        if self.has_crashed() {
            return Err(StorageError::Injected);
        }
        let n = self.inner.steps.fetch_add(1, Ordering::SeqCst);
        Ok(n >= self.inner.crash_at.load(Ordering::SeqCst))
    }

    fn power_loss(&self) -> StorageError {
        self.inner.crashed.store(true, Ordering::SeqCst);
        let paths = std::mem::take(&mut *self.inner.unsynced.lock().unwrap());
        for p in paths {
            if let Ok(meta) = fs::metadata(&p)
                && meta.is_file()
                && let Ok(f) = fs::OpenOptions::new().write(true).open(&p)
            {
                let _ = f.set_len(meta.len() / 2);
            }
        }
        StorageError::Injected
    }

    /// Creates a directory (and parents). Not an error if it exists.
    pub fn create_dir_all(&self, path: &Path) -> Result<()> {
        if self.step()? {
            return Err(self.power_loss());
        }
        fs::create_dir_all(path).map_err(io_err(path))
    }

    /// Creates a directory; fails with `AlreadyExists` if it exists.
    pub fn create_dir(&self, path: &Path) -> Result<()> {
        if self.step()? {
            return Err(self.power_loss());
        }
        match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(StorageError::AlreadyExists(path.into())),
            Err(e) => Err(io_err(path)(e)),
        }
    }

    /// Writes `bytes` to `path` (created or truncated), without `fsync`.
    pub fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let crash = self.step()?;
        let mut f = fs::File::create(path).map_err(io_err(path))?;
        f.write_all(bytes).map_err(io_err(path))?;
        self.inner.unsynced.lock().unwrap().push(path.to_path_buf());
        if crash {
            return Err(self.power_loss());
        }
        Ok(())
    }

    /// `fsync` of a file or a directory.
    pub fn sync(&self, path: &Path) -> Result<()> {
        if self.step()? {
            return Err(self.power_loss());
        }
        fs::File::open(path).and_then(|f| f.sync_all()).map_err(io_err(path))?;
        self.inner.unsynced.lock().unwrap().retain(|p| p != path);
        Ok(())
    }

    pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        if self.step()? {
            return Err(self.power_loss());
        }
        fs::rename(from, to).map_err(io_err(from))?;
        for p in self.inner.unsynced.lock().unwrap().iter_mut() {
            if p == from {
                *p = to.to_path_buf();
            } else if let Ok(rest) = p.strip_prefix(from) {
                *p = to.join(rest);
            }
        }
        Ok(())
    }

    /// Deletes a file; a missing file is not an error.
    pub fn remove_file(&self, path: &Path) -> Result<()> {
        if self.step()? {
            return Err(self.power_loss());
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(path)(e)),
        }
    }

    /// Deletes a directory tree, one step per entry (so a crash can leave it
    /// half deleted). A missing path is not an error.
    pub fn remove_tree(&self, path: &Path) -> Result<()> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_err(path)(e)),
        };
        if !meta.is_dir() {
            return self.remove_file(path);
        }
        let mut children: Vec<PathBuf> =
            fs::read_dir(path).map_err(io_err(path))?.filter_map(|e| e.ok().map(|e| e.path())).collect();
        children.sort();
        for c in children {
            self.remove_tree(&c)?;
        }
        if self.step()? {
            return Err(self.power_loss());
        }
        match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(path)(e)),
        }
    }

    /// Write + `fsync` of the file (two steps).
    pub fn write_synced(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.write_file(path, bytes)?;
        self.sync(path)
    }

    /// Atomic single-file write (docs/design.md, "Crash-injection `Io` layer"): `<path>.tmp`, fsync, rename,
    /// fsync directory (four steps).
    pub fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let tmp = tmp_path(path);
        self.write_synced(&tmp, bytes)?;
        self.rename(&tmp, path)?;
        self.sync(path.parent().unwrap_or_else(|| Path::new(".")))
    }
}

/// `<path>.tmp` (appends to the file name).
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Names of the entries of `dir` (empty if it does not exist). Not a step.
pub fn list_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = match fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).collect(),
        Err(_) => Vec::new(),
    };
    v.sort();
    v
}

/// Serialises to pretty JSON with a trailing newline.
pub fn to_json_pretty<T: serde::Serialize>(path: &Path, v: &T) -> Result<Vec<u8>> {
    let mut b = serde_json::to_vec_pretty(v).map_err(|source| StorageError::Json { path: path.into(), source })?;
    b.push(b'\n');
    Ok(b)
}

/// Reads and parses a JSON file.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let b = fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            StorageError::NotFound(path.into())
        } else {
            io_err(path)(e)
        }
    })?;
    serde_json::from_slice(&b).map_err(|source| StorageError::Json { path: path.into(), source })
}
