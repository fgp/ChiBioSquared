//! The reactor processes' memory limit (docs/design.md, "Limits"): each
//! reactor process runs in a memory cgroup of its own whose limit the
//! supervisor sets. Over the limit the kernel kills the process; the
//! supervisor restarts it as after any other exit. (Not `RLIMIT_AS`:
//! mimalloc and the threads' stacks reserve far more address space than
//! they use.)
//!
//! It needs the supervisor's cgroup delegated with the memory controller
//! (`Delegate=memory` in `chibiosq.service`) and the supervisor alone in
//! it at start, as under systemd. The supervisor moves itself into the
//! leaf `supervisor` (the HAL, the datalogger and the manager inherit
//! it) and puts each reactor process into `reactor-<device>` before it
//! runs. Where that isn't possible (no memory controller, not delegated,
//! the cgroup shared with other processes as in tests and on a dev PC) it
//! logs why and runs the reactors without the limit.
//!
//! Two layouts:
//! * **cgroup v2** (unified), used when the supervisor's v2 cgroup has the
//!   `memory` controller: `memory.max`, and `+memory` in the base's
//!   `cgroup.subtree_control`.
//! * **cgroup v1**, otherwise (the BeagleBone's Debian 10: systemd's
//!   hybrid layout, v2 without controllers): the `memory` hierarchy only
//!   (the other v1 controllers are left alone), found from its line
//!   `N:memory:<path>` in `/proc/self/cgroup` and its mount in
//!   `/proc/self/mountinfo`. `memory.limit_in_bytes`, and
//!   `memory.memsw.limit_in_bytes` (memory + swap) where the kernel has
//!   it, so swap can't dodge the limit. `memory.use_hierarchy` is left
//!   as it is: a cgroup's own limit holds for its own processes either
//!   way (with 1, as systemd sets it, the service's cgroup, which has no
//!   limit, also counts its subgroups). With `memory.oom_control`'s
//!   default `oom_kill_disable 0` the kernel's OOM killer kills the
//!   process over the limit (SIGKILL), as in v2.
//!
//! The paths come from the mount table, nothing is hard-coded (tests use
//! a fake tree, [`ReactorCgroups::try_setup_from`]).

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chibio_api::DeviceId;

/// The cgroups of the reactor processes.
#[derive(Debug)]
pub struct ReactorCgroups {
    /// The supervisor's (delegated) cgroup.
    base: PathBuf,
    /// The layout.
    kind: Kind,
    /// The limit of each reactor's cgroup, bytes.
    max: u64,
}

/// The cgroup layout in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Unified: `memory.max`.
    V2,
    /// The v1 memory hierarchy: `memory.limit_in_bytes`, and with `memsw`
    /// also `memory.memsw.limit_in_bytes`.
    V1 { memsw: bool },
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

/// The directory of the cgroup `path` (from `/proc/self/cgroup`) in the
/// hierarchy mounted per `mountinfo` (`/proc/self/mountinfo`) with file
/// system type `fstype` and, if given, the super option `option`: the
/// mount point joined with `path` below the mount's root.
fn cgroup_dir(mountinfo: &str, fstype: &str, option: Option<&str>, path: &str) -> Option<PathBuf> {
    mountinfo.lines().find_map(|l| {
        // id parent major:minor root mount-point options [optional...] - fstype source super-options
        let (pre, post) = l.split_once(" - ")?;
        let pre: Vec<&str> = pre.split(' ').collect();
        let mut post = post.split(' ');
        if post.next()? != fstype {
            return None;
        }
        if let Some(o) = option {
            if !post.nth(1)?.split(',').any(|x| x == o) {
                return None;
            }
        }
        let (root, mnt) = (*pre.get(3)?, *pre.get(4)?);
        let rel = path.strip_prefix(root.trim_end_matches('/')).filter(|r| r.is_empty() || r.starts_with('/'))?;
        Some(Path::new(mnt).join(rel.trim_start_matches('/')))
    })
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
        let r = read(Path::new("/proc/self/cgroup")).and_then(|own| {
            let mountinfo = read(Path::new("/proc/self/mountinfo"))?;
            Self::try_setup_from(&own, &mountinfo, std::process::id(), max)
        });
        match r {
            Ok(c) => {
                tracing::info!(cgroup = %c.base.display(), layout = ?c.kind, max_mib = max >> 20, "reactor memory limit: on");
                Some(c)
            }
            Err(e) => {
                tracing::warn!("reactor memory limit: off, running without it ({e})");
                None
            }
        }
    }

    /// [`setup`](Self::setup) from the texts of `/proc/self/cgroup` and
    /// `/proc/self/mountinfo` and the supervisor's pid `me`.
    fn try_setup_from(own: &str, mountinfo: &str, me: u32, max: u64) -> Result<ReactorCgroups, String> {
        let me = me.to_string();
        // v2, if its cgroup has the memory controller.
        let v2 = own
            .lines()
            .find_map(|l| l.strip_prefix("0::"))
            .and_then(|rel| cgroup_dir(mountinfo, "cgroup2", None, rel.trim()));
        let v2_reason = match &v2 {
            None => "no cgroup v2 hierarchy".to_string(),
            Some(base) => match read(&base.join("cgroup.controllers")) {
                Ok(c) if c.split_whitespace().any(|c| c == "memory") => {
                    let base = base.clone();
                    Self::own_leaf(&base, &me)?;
                    write(&base.join("cgroup.subtree_control"), "+memory")?;
                    return Ok(ReactorCgroups { base, kind: Kind::V2, max });
                }
                Ok(_) => format!("the v2 memory controller is not delegated to {}", base.display()),
                Err(e) => e,
            },
        };
        // v1: the memory hierarchy.
        let Some(rel) = own.lines().find_map(|l| {
            let mut f = l.splitn(3, ':');
            let (_, ctl, path) = (f.next()?, f.next()?, f.next()?);
            ctl.split(',').any(|c| c == "memory").then_some(path.trim())
        }) else {
            return Err(format!("{v2_reason}; no cgroup v1 memory hierarchy"));
        };
        let base = cgroup_dir(mountinfo, "cgroup", Some("memory"), rel)
            .ok_or_else(|| format!("{v2_reason}; the cgroup v1 memory hierarchy is not mounted here"))?;
        Self::own_leaf(&base, &me)?;
        let memsw = base.join("memory.memsw.limit_in_bytes").exists();
        Ok(ReactorCgroups { base, kind: Kind::V1 { memsw }, max })
    }

    /// Checks that `base` holds only the supervisor (`me`) and moves it
    /// into the leaf `supervisor`.
    fn own_leaf(base: &Path, me: &str) -> Result<(), String> {
        let procs = read(&base.join("cgroup.procs"))?;
        if procs.lines().any(|p| p.trim() != me) {
            return Err(format!("{} holds other processes than the supervisor (not a delegated service cgroup)", base.display()));
        }
        let leaf = base.join("supervisor");
        mkdir(&leaf)?;
        write(&leaf.join("cgroup.procs"), me)
    }

    /// The `cgroup.procs` file of `device`'s cgroup, created with its
    /// limit: the reactor process writes itself into it before exec
    /// ([`Proc::spawn`](crate::children::Proc::spawn)). `None` (logged) if
    /// that fails: the process runs without the limit.
    pub fn prepare(&self, device: &DeviceId) -> Option<CString> {
        let dir = self.base.join(format!("reactor-{device}"));
        let max = self.max.to_string();
        let r = mkdir(&dir).and_then(|()| match self.kind {
            Kind::V2 => write(&dir.join("memory.max"), &max),
            Kind::V1 { memsw } => {
                write(&dir.join("memory.limit_in_bytes"), &max)?;
                // memory + swap, so swap can't dodge the limit (must be
                // at least memory.limit_in_bytes: written after it).
                if memsw {
                    if let Err(e) = write(&dir.join("memory.memsw.limit_in_bytes"), &max) {
                        tracing::debug!(device = %device, "no memory+swap limit ({e})");
                    }
                }
                Ok(())
            }
        });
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

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 4242;
    const MAX: u64 = 32 << 20;

    fn dev() -> DeviceId {
        DeviceId::new("M0".to_string()).unwrap()
    }

    fn rd(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    /// A pure v2 system (a dev PC, the v2 path as before): the cgroup
    /// delegated with `memory`.
    #[test]
    fn v2_delegated() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().join("system.slice/chibiosq.service");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("cgroup.controllers"), "cpu io memory pids\n").unwrap();
        std::fs::write(base.join("cgroup.procs"), format!("{ME}\n")).unwrap();
        let own = "0::/system.slice/chibiosq.service\n";
        let mi = format!("35 24 0:30 / {} rw,nosuid,nodev,noexec,relatime shared:9 - cgroup2 cgroup2 rw,nsdelegate\n", t.path().display());
        let c = ReactorCgroups::try_setup_from(own, &mi, ME, MAX).unwrap();
        assert_eq!(c.kind, Kind::V2);
        assert_eq!(c.base, base);
        assert_eq!(rd(&base.join("supervisor/cgroup.procs")), ME.to_string());
        assert_eq!(rd(&base.join("cgroup.subtree_control")), "+memory");
        let procs = c.prepare(&dev()).unwrap();
        assert_eq!(procs.to_str().unwrap(), base.join("reactor-M0/cgroup.procs").to_str().unwrap());
        assert_eq!(rd(&base.join("reactor-M0/memory.max")), MAX.to_string());
        assert!(!base.join("reactor-M0/memory.limit_in_bytes").exists());
    }

    /// v2 with the memory controller but other processes in the cgroup (a
    /// dev PC's session): off, no fall-back to v1.
    #[test]
    fn v2_shared_is_off() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path().join("user.slice/session-1.scope");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("cgroup.controllers"), "memory pids\n").unwrap();
        std::fs::write(base.join("cgroup.procs"), format!("{ME}\n17\n")).unwrap();
        let own = "0::/user.slice/session-1.scope\n";
        let mi = format!("35 24 0:30 / {} rw - cgroup2 cgroup2 rw\n", t.path().display());
        let e = ReactorCgroups::try_setup_from(own, &mi, ME, MAX).unwrap_err();
        assert!(e.contains("other processes"), "{e}");
        assert!(!base.join("supervisor").exists());
    }

    /// The device's hybrid layout (Debian 10, systemd 241): v2 mounted at
    /// `unified` without controllers, v1 hierarchies, memory among them.
    fn hybrid(t: &Path, memsw: bool, procs: &str) -> (String, String, PathBuf) {
        let base = t.join("memory/system.slice/chibiosq.service");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(t.join("unified/system.slice/chibiosq.service")).unwrap();
        std::fs::write(t.join("unified/system.slice/chibiosq.service/cgroup.controllers"), "").unwrap();
        std::fs::write(base.join("cgroup.procs"), procs).unwrap();
        std::fs::write(base.join("memory.limit_in_bytes"), "9223372036854771712\n").unwrap();
        std::fs::write(base.join("memory.use_hierarchy"), "1\n").unwrap();
        if memsw {
            std::fs::write(base.join("memory.memsw.limit_in_bytes"), "9223372036854771712\n").unwrap();
        }
        let own = "\
11:pids:/system.slice/chibiosq.service
6:cpu,cpuacct:/system.slice/chibiosq.service
4:memory:/system.slice/chibiosq.service
1:name=systemd:/system.slice/chibiosq.service
0::/system.slice/chibiosq.service
"
        .to_string();
        let d = t.display();
        let mi = format!(
            "\
21 1 179:1 / / rw,noatime shared:1 - ext4 /dev/mmcblk0p1 rw,errors=remount-ro
25 18 0:23 / {d} ro,nosuid,nodev,noexec shared:6 - tmpfs tmpfs ro,mode=755
26 25 0:24 / {d}/unified rw,nosuid,nodev,noexec,relatime shared:7 - cgroup2 cgroup2 rw
27 25 0:25 / {d}/systemd rw,nosuid,nodev,noexec,relatime shared:8 - cgroup cgroup rw,xattr,name=systemd
30 25 0:28 / {d}/cpu,cpuacct rw,nosuid,nodev,noexec,relatime shared:11 - cgroup cgroup rw,cpu,cpuacct
32 25 0:30 / {d}/memory rw,nosuid,nodev,noexec,relatime shared:13 - cgroup cgroup rw,memory
37 25 0:35 / {d}/pids rw,nosuid,nodev,noexec,relatime shared:18 - cgroup cgroup rw,pids
"
        );
        (own, mi, base)
    }

    #[test]
    fn v1_hybrid() {
        let t = tempfile::tempdir().unwrap();
        let (own, mi, base) = hybrid(t.path(), true, &format!("{ME}\n"));
        let c = ReactorCgroups::try_setup_from(&own, &mi, ME, MAX).unwrap();
        assert_eq!(c.kind, Kind::V1 { memsw: true });
        assert_eq!(c.base, base);
        assert_eq!(rd(&base.join("supervisor/cgroup.procs")), ME.to_string());
        // No v2 files, use_hierarchy untouched, other hierarchies untouched.
        assert!(!base.join("cgroup.subtree_control").exists());
        assert_eq!(rd(&base.join("memory.use_hierarchy")), "1\n");
        assert!(!t.path().join("pids/system.slice").exists());
        assert!(!t.path().join("unified/system.slice/chibiosq.service/supervisor").exists());
        let procs = c.prepare(&dev()).unwrap();
        assert_eq!(procs.to_str().unwrap(), base.join("reactor-M0/cgroup.procs").to_str().unwrap());
        assert_eq!(rd(&base.join("reactor-M0/memory.limit_in_bytes")), MAX.to_string());
        assert_eq!(rd(&base.join("reactor-M0/memory.memsw.limit_in_bytes")), MAX.to_string());
        assert!(!base.join("reactor-M0/memory.max").exists());
        // A restart of the reactor process: the cgroup exists already.
        assert!(c.prepare(&dev()).is_some());
    }

    #[test]
    fn v1_without_swap_accounting() {
        let t = tempfile::tempdir().unwrap();
        let (own, mi, base) = hybrid(t.path(), false, &format!("{ME}\n"));
        let c = ReactorCgroups::try_setup_from(&own, &mi, ME, MAX).unwrap();
        assert_eq!(c.kind, Kind::V1 { memsw: false });
        c.prepare(&dev()).unwrap();
        assert_eq!(rd(&base.join("reactor-M0/memory.limit_in_bytes")), MAX.to_string());
        assert!(!base.join("reactor-M0/memory.memsw.limit_in_bytes").exists());
    }

    /// An ssh session's scope on the device: other processes in it.
    #[test]
    fn v1_shared_is_off() {
        let t = tempfile::tempdir().unwrap();
        let (own, mi, base) = hybrid(t.path(), true, &format!("17\n{ME}\n"));
        let e = ReactorCgroups::try_setup_from(&own, &mi, ME, MAX).unwrap_err();
        assert!(e.contains("other processes"), "{e}");
        assert!(!base.join("supervisor").exists());
    }

    /// v1 memory in /proc/self/cgroup but not mounted: off, with both
    /// reasons.
    #[test]
    fn v1_not_mounted() {
        let own = "4:memory:/system.slice/chibiosq.service\n0::/system.slice/chibiosq.service\n";
        let e = ReactorCgroups::try_setup_from(own, "", ME, MAX).unwrap_err();
        assert!(e.contains("no cgroup v2 hierarchy") && e.contains("not mounted"), "{e}");
    }

    /// A mount whose root is not the hierarchy's root (a container).
    #[test]
    fn mount_root_below_hierarchy_root() {
        let mi = "32 25 0:30 /lxc/c1 /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n";
        assert_eq!(
            cgroup_dir(mi, "cgroup", Some("memory"), "/lxc/c1/system.slice/x.service"),
            Some(PathBuf::from("/sys/fs/cgroup/memory/system.slice/x.service"))
        );
        assert_eq!(cgroup_dir(mi, "cgroup", Some("memory"), "/lxc/c10/y"), None);
        assert_eq!(cgroup_dir(mi, "cgroup", Some("cpu"), "/lxc/c1/y"), None);
    }
}
