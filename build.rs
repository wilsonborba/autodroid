use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};

const ICT_OFFSET_SECS: i32 = 7 * 3600;

fn main() {
    println!("cargo:rerun-if-env-changed=AUTODROID_DEPLOYED_AT");
    println!("cargo:rerun-if-changed=migrations/sqlite");
    println!("cargo:rerun-if-changed=migrations/postgres");

    let ict = FixedOffset::east_opt(ICT_OFFSET_SECS).expect("ICT offset +07:00 is valid");
    let deployed_at = match std::env::var("AUTODROID_DEPLOYED_AT") {
        Ok(raw) if !raw.trim().is_empty() => {
            let parsed = DateTime::parse_from_rfc3339(raw.trim()).unwrap_or_else(|err| {
                panic!("AUTODROID_DEPLOYED_AT must be a valid RFC 3339 timestamp: {err}")
            });
            parsed
                .with_timezone(&ict)
                .to_rfc3339_opts(SecondsFormat::Secs, false)
        }
        _ => Utc::now()
            .with_timezone(&ict)
            .to_rfc3339_opts(SecondsFormat::Secs, false),
    };

    println!("cargo:rustc-env=AUTODROID_DEPLOYED_AT={deployed_at}");
}
