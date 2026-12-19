use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IosAdapterStatus {
    pub platform: String,
    pub enabled: bool,
    pub experimental: bool,
    pub supported_on_host: bool,
    pub tooling_available: bool,
    pub required_for_android: bool,
    pub automation_verified: bool,
    pub status: String,
    pub message: String,
    pub capabilities: Vec<String>,
}

pub trait IosDeviceAdapter: Send + Sync {
    fn status(&self) -> BoxFuture<'_, IosAdapterStatus>;
}

#[derive(Debug, Clone, Default)]
pub struct ExperimentalIosStub;

impl ExperimentalIosStub {
    pub fn new() -> Self {
        Self
    }
}

impl IosDeviceAdapter for ExperimentalIosStub {
    fn status(&self) -> BoxFuture<'_, IosAdapterStatus> {
        Box::pin(async move {
            let supported_on_host = cfg!(target_os = "macos");
            IosAdapterStatus {
                platform: "ios".to_owned(),
                enabled: false,
                experimental: true,
                supported_on_host,
                tooling_available: false,
                required_for_android: false,
                automation_verified: false,
                status: "disabled_experimental".to_owned(),
                message: "Optional experimental iOS adapter is disabled. Android hosts do not require Apple tooling, and physical iOS automation is not claimed as verified.".to_owned(),
                capabilities: Vec::new(),
            }
        })
    }
}
