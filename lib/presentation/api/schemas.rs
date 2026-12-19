use serde::Deserialize;

pub use crate::domain::models::{
    HealthData, ReadyData, StorageComponentStatus, StorageReadiness, VersionData,
};

#[derive(Debug, Default, Deserialize)]
pub struct LogsStreamQuery {
    pub limit: Option<usize>,
}
