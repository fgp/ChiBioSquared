//! The per-process RPC runtime (docs/design.md, "Transport"): multi-thread, 2 workers.
//! HAL executors, script threads and the supervisor's child management stay
//! plain threads.

use std::sync::OnceLock;

use tokio::runtime::{Builder, Handle, Runtime};

/// An owned tokio runtime for RPC servers and clients.
pub struct RpcRuntime {
    rt: Runtime,
}

impl RpcRuntime {
    /// A runtime with 2 worker threads.
    pub fn new() -> std::io::Result<Self> {
        Self::with_workers(2)
    }

    pub fn with_workers(workers: usize) -> std::io::Result<Self> {
        let rt = Builder::new_multi_thread().worker_threads(workers).thread_name("manager-client").enable_all().build()?;
        Ok(RpcRuntime { rt })
    }

    pub fn handle(&self) -> Handle {
        self.rt.handle().clone()
    }
}

static GLOBAL: OnceLock<Runtime> = OnceLock::new();

/// A handle to a lazily created process-global RPC runtime (2 workers), used
/// by the blocking facades when no handle is given. It lives until the
/// process exits.
pub fn global_handle() -> Handle {
    GLOBAL
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("manager-client")
                .enable_all()
                .build()
                .expect("cannot start the RPC runtime")
        })
        .handle()
        .clone()
}

static HELPER: OnceLock<Runtime> = OnceLock::new();

/// The helper runtime (1 worker, created lazily) on which the blocking
/// facades run a call made from inside a tokio runtime context, so that the
/// call never depends on the runtime whose thread it blocks.
pub fn facade_helper_handle() -> Handle {
    HELPER
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("manager-client-helper")
                .enable_all()
                .build()
                .expect("cannot start the RPC helper runtime")
        })
        .handle()
        .clone()
}
