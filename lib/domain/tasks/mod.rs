pub mod dispatcher;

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
