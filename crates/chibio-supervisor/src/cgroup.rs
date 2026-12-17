//! The reactor processes' memory limit (docs/design.md, "Limits"): each
//! reactor process runs in a cgroup (v2) of its own whose `memory.max`
//! the supervisor sets. Over the limit the kernel kills the process; the
//! supervisor restarts it as after any other exit. (Not `RLIMIT_AS`:
//! mimalloc and the threads' stacks reserve far more address space than
//! they use.)
//!
//! It needs the supervisor's cgroup delegated with the memory controller
//! (`Delegate=memory` in `chibiosq.service`) and the supervisor alone in
//! it at start, as under systemd. The supervisor moves itself into the
//! leaf `supervisor` (the HAL, the datalogger and the manager inherit
//! it), enables `memory` for the subtree, and puts each reactor process
//! into `reactor-<device>` before it runs. Where that isn't possible (no
//! cgroup v2, not delegated, the cgroup shared with other processes as in
//! tests and on a dev PC) it logs why and runs the reactors without the
//! limit.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chibio_api::DeviceId;

/// The cgroups of the reactor processes.
#[derive(Debug)]
pub struct ReactorCgroups {
    /// The supervisor's (delegated) cgroup.
    base: PathBuf,
    /// `memory.max` of each reactor's cgroup, bytes.
    max: u64,
}

fn read(p: &Path) -> Result<String, String> {
    std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))
}

fn write(p: &Path, s: &str) -> Result<(), String> {
    std::fs::write(p, s).map_err(|e| format!("{}: {e}", p.display()))
}

fn mkdir(p: &Path) -> Result<(), String> {
    match std::fs::create_dir(p) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(format!("{}: {e}", p.display())),
        _ => Ok(()),
    }
}

impl ReactorCgroups {
    /// Sets up the cgroups for a limit of `max` bytes per reactor process
    /// (0: no limit). `None` (logged) if there is no limit or it can't be
    /// had here. Call before any child is spawned.
    pub fn setup(max: u64) -> Option<ReactorCgroups> {
        if max == 0 {
            tracing::info!("reactor memory limit: off");
            return None;
        }
        match Self::try_setup(max) {
            Ok(c) => {
                tracing::info!(cgroup = %c.base.display(), max_mib = max >> 20, "reactor memory limit: on");
                Some(c)
            }
            Err(e) => {
                tracing::warn!("reactor memory limit: off, running without it ({e})");
                None
            }
        }
    }

    fn try_setup(max: u64) -> Result<ReactorCgroups, String> {
        let own = read(Path::new("/proc/self/cgroup"))?;
        let rel = own.lines().find_map(|l| l.strip_prefix("0::")).ok_or("no cgroup v2 hierarchy")?;
        let base = Path::new("/sys/fs/cgroup").join(rel.trim().trim_start_matches('/'));
        let controllers = read(&base.join("cgroup.controllers"))?;
        if !controllers.split_whitespace().any(|c| c == "memory") {
            return Err(format!("the memory controller is not delegated to {}", base.display()));
        }
        let me = std::process::id().to_string();
        let procs = read(&base.join("cgroup.procs"))?;
        if procs.lines().any(|p| p.trim() != me) {
            return Err(format!("{} holds other processes than the supervisor (not a delegated service cgroup)", base.display()));
        }
        let leaf = base.join("supervisor");
        mkdir(&leaf)?;
        write(&leaf.join("cgroup.procs"), &me)?;
        write(&base.join("cgroup.subtree_control"), "+memory")?;
        Ok(ReactorCgroups { base, max })
    }

    /// The `cgroup.procs` file of `device`'s cgroup, created with its
    /// `memory.max`: the reactor process writes itself into it before
    /// exec ([`Proc::spawn`](crate::children::Proc::spawn)). `None`
    /// (logged) if that fails: the process runs without the limit.
    pub fn prepare(&self, device: &DeviceId) -> Option<CString> {
        let dir = self.base.join(format!("reactor-{device}"));
        let r = mkdir(&dir).and_then(|()| write(&dir.join("memory.max"), &self.max.to_string()));
        if let Err(e) = r {
            tracing::warn!(device = %device, "no memory limit for this reactor process ({e})");
            return None;
        }
        CString::new(dir.join("cgroup.procs").as_os_str().as_bytes()).ok()
    }
}

/// In the child, between fork and exec: moves the calling process into the
/// cgroup whose `cgroup.procs` is `procs` (writing `0` names the writer).
/// Only async-signal-safe calls.
pub fn enter(procs: &CString) -> std::io::Result<()> {
    // SAFETY: open/write/close on a NUL-terminated path and a static buffer.
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = libc::write(fd, b"0".as_ptr().cast(), 1);
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if n != 1 {
            return Err(err);
        }
    }
    Ok(())
}
