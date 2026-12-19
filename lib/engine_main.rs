use std::process::ExitCode;

use autodroid::core::settings::ServiceKind;

#[tokio::main]
async fn main() -> ExitCode {
    autodroid::run_service(ServiceKind::Engine).await
}
