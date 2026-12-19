use axum::http::HeaderMap;
use chrono::{FixedOffset, SecondsFormat, Utc};
use sha2::{Digest, Sha256};

pub const X_UUID_HEADER: &str = "x-uuid";
const ICT_OFFSET_SECS: i32 = 7 * 3600;

pub fn extract_user_uuid(headers: &HeaderMap) -> Option<String> {
    headers
        .get(X_UUID_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

pub fn now_utc_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn now_ict_rfc3339() -> String {
    let ict = FixedOffset::east_opt(ICT_OFFSET_SECS).expect("ICT offset +07:00 is valid");
    Utc::now()
        .with_timezone(&ict)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    hex::encode(digest)
}
