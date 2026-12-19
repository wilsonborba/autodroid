pub mod cloud_sync;
pub mod dispatcher;

pub use cloud_sync::{
    BoxFuture, CloudSyncTask, CommandExecutionOutcome, DefaultSnapshotProvider,
    HeartbeatSnapshotProvider, NoopCommandHandler, RemoteCommandHandler, SyncCycleOutcome,
};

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
