pub mod cloud_sync;
pub mod dispatcher;

pub use cloud_sync::{
    BoxFuture, CloudSyncTask, CommandExecutionOutcome, DefaultSnapshotProvider,
    EngineRemoteCommandHandler, EngineSnapshotProvider, HeartbeatSnapshotProvider,
    NoopCommandHandler, RemoteCommandHandler, SyncCycleOutcome,
};
pub use dispatcher::{DispatcherConfig, DispatcherTask, EngineStepExecutor, QueueDispatcher};

use crate::core::settings::ServiceKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskRegistry {
    pub service: ServiceKind,
}

impl TaskRegistry {
    pub fn new(service: ServiceKind) -> Self {
        Self { service }
    }
}
