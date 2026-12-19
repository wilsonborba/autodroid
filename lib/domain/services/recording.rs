use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::sync::LazyLock;
use thiserror::Error;
use uuid::Uuid;

use crate::core::logs::Redactor;
use crate::dal::DbPool;
use crate::domain::models::{
    ActionObservation, ActionOutcomeKind, RecordObservationResult, RecordedScreen,
    RecordedTransition, ScreenElement, ScreenMatch, ScreenObservation, ScreenSnapshot,
};

const STRUCTURAL_MATCH_THRESHOLD: f64 = 0.75;
const EWMA_ALPHA: f64 = 0.30;

#[derive(Debug, Error)]
pub enum RecordingError {
    #[error("validation error: {0}")]
    Validation(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("database error: {0}")]
    Database(String),
}

impl From<sqlx::Error> for RecordingError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err.to_string())
    }
}

fn is_dynamic_container_class(class_name: &str) -> bool {
    let lower = class_name.to_ascii_lowercase();
    lower.contains("recyclerview")
        || lower.contains("listview")
        || lower.contains("gridview")
        || lower.contains("viewpager")
        || lower.contains("webview")
}

fn is_dynamic_resource_id(resource_id: &str) -> bool {
    let lower = resource_id.to_ascii_lowercase();
    [
        "item_",
        "_item",
        "row_",
        "_row",
        "result_item",
        "empty_state",
        "empty_results",
        "no_results",
        "result_count",
        "results_count",
        "timestamp",
        "badge",
        "unread_count",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_dynamic_role(role: &str) -> bool {
    let lower = role.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "list_item" | "result_item" | "dynamic" | "empty_state" | "empty_results"
    )
}

fn is_dynamic_text(text: &str) -> bool {
    static DYNAMIC_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(\d+\s*(results?|items?|matches?|found)?|no\s+results?(\s+found)?|nothing\s+found|empty|loading\.{0,3})$")
            .expect("valid dynamic text regex")
    });
    DYNAMIC_TEXT_RE.is_match(text.trim())
}

fn extract_xml_attr(attrs: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    if let Some(start) = attrs.find(&needle) {
        let rest = &attrs[start + needle.len()..];
        if let Some(end) = rest.find('"') {
            let val = rest[..end].trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

pub fn parse_elements_from_xml(xml: &str) -> Vec<ScreenElement> {
    let mut elements = Vec::new();
    let mut dynamic_container_depth: usize = 0;
    let mut cursor = 0;

    while let Some(rel_start) = xml[cursor..].find('<') {
        let tag_start = cursor + rel_start;
        let Some(rel_end) = xml[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + rel_end;
        let tag = xml[tag_start + 1..tag_end].trim();
        cursor = tag_end + 1;

        if tag.starts_with("?xml") || tag.starts_with('!') {
            continue;
        }
        if tag.starts_with('/') {
            if tag.starts_with("/node") {
                dynamic_container_depth = dynamic_container_depth.saturating_sub(1);
            }
            continue;
        }
        if !tag.starts_with("node") {
            continue;
        }

        let self_closing = tag.ends_with('/');
        let attrs = tag.trim_start_matches("node").trim_end_matches('/');
        let class_name = extract_xml_attr(attrs, "class");
        let resource_id = extract_xml_attr(attrs, "resource-id");
        let text = extract_xml_attr(attrs, "text");
        let content_desc = extract_xml_attr(attrs, "content-desc");
        let clickable = extract_xml_attr(attrs, "clickable").as_deref() == Some("true");
        let scrollable = extract_xml_attr(attrs, "scrollable").as_deref() == Some("true");
        let editable = class_name
            .as_deref()
            .map(|c| c.to_ascii_lowercase().contains("edittext"))
            .unwrap_or(false);

        let is_container = class_name
            .as_deref()
            .map(is_dynamic_container_class)
            .unwrap_or(false);
        let inside_dynamic = dynamic_container_depth > 0;

        elements.push(ScreenElement {
            resource_id,
            class_name,
            text,
            content_desc,
            clickable,
            editable,
            scrollable,
            is_dynamic_content: inside_dynamic,
            container_role: if is_container {
                Some("results_list".to_owned())
            } else {
                None
            },
        });

        if !self_closing && (is_container || dynamic_container_depth > 0) {
            dynamic_container_depth += 1;
        }
    }

    elements
}

fn canonical_element_tokens(snapshot: &ScreenSnapshot) -> BTreeSet<String> {
    let parsed_xml;
    let elements: &[ScreenElement] = if snapshot.elements.is_empty() {
        if let Some(xml) = snapshot.hierarchy_xml.as_deref() {
            parsed_xml = parse_elements_from_xml(xml);
            &parsed_xml
        } else {
            &[]
        }
    } else {
        &snapshot.elements
    };

    let mut tokens = BTreeSet::new();
    for el in elements {
        let is_container = el
            .class_name
            .as_deref()
            .map(is_dynamic_container_class)
            .unwrap_or(false)
            || el
                .container_role
                .as_deref()
                .map(|r| r.eq_ignore_ascii_case("results_list") || r.eq_ignore_ascii_case("feed"))
                .unwrap_or(false);

        if is_container {
            let cls = el
                .class_name
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let rid = el
                .resource_id
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            tokens.insert(format!(
                "container|cls={cls}|id={rid}|scroll={}",
                el.scrollable
            ));
            continue;
        }

        let role_dynamic = el
            .container_role
            .as_deref()
            .map(is_dynamic_role)
            .unwrap_or(false);
        let id_dynamic = el
            .resource_id
            .as_deref()
            .map(is_dynamic_resource_id)
            .unwrap_or(false);
        let text_dynamic = el.text.as_deref().map(is_dynamic_text).unwrap_or(false)
            && !el.clickable
            && !el.editable;

        if el.is_dynamic_content || role_dynamic || id_dynamic || text_dynamic {
            continue;
        }

        let cls = el
            .class_name
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let rid = el
            .resource_id
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let label = if el.editable {
            String::new()
        } else {
            el.content_desc
                .as_deref()
                .or(el.text.as_deref())
                .filter(|t| !is_dynamic_text(t))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        };

        if cls.is_empty() && rid.is_empty() && label.is_empty() {
            continue;
        }

        tokens.insert(format!(
            "el|cls={cls}|id={rid}|lbl={label}|clk={}|edt={}|scr={}",
            el.clickable, el.editable, el.scrollable
        ));
    }
    tokens
}

pub fn compute_screen_fingerprint(snapshot: &ScreenSnapshot) -> (String, String) {
    let pkg = snapshot.package_name.trim().to_ascii_lowercase();
    let act = snapshot
        .activity_name
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let title = snapshot
        .title
        .as_deref()
        .filter(|t| !is_dynamic_text(t))
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let tokens = canonical_element_tokens(snapshot);
    let joined: Vec<&str> = tokens.iter().map(String::as_str).collect();
    let structural_signature = format!(
        "pkg={pkg};act={act};title={title};els=[{}]",
        joined.join(",")
    );

    let mut hasher = Sha256::new();
    hasher.update(structural_signature.as_bytes());
    let fingerprint = hex::encode(hasher.finalize());
    (fingerprint, structural_signature)
}

fn signature_tokens(sig: &str) -> BTreeSet<String> {
    if let Some(start) = sig.find("els=[") {
        let rest = &sig[start + 5..];
        let body = rest.strip_suffix(']').unwrap_or(rest);
        if body.is_empty() {
            return BTreeSet::new();
        }
        return body
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    BTreeSet::new()
}

pub fn match_screen(
    snapshot: &ScreenSnapshot,
    candidates: &[RecordedScreen],
) -> Option<ScreenMatch> {
    let (fingerprint, sig) = compute_screen_fingerprint(snapshot);
    let pkg = snapshot.package_name.trim().to_ascii_lowercase();

    for candidate in candidates {
        if candidate.package_name.trim().to_ascii_lowercase() == pkg
            && candidate.fingerprint == fingerprint
        {
            return Some(ScreenMatch {
                screen: candidate.clone(),
                similarity: 1.0,
                exact_fingerprint: true,
            });
        }
    }

    let snap_tokens = signature_tokens(&sig);
    let snap_act = snapshot
        .activity_name
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());

    let mut best: Option<ScreenMatch> = None;

    for candidate in candidates {
        if candidate.package_name.trim().to_ascii_lowercase() != pkg {
            continue;
        }
        let cand_act = candidate
            .activity_name
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());
        if let (Some(a), Some(b)) = (&snap_act, &cand_act)
            && !a.is_empty()
            && !b.is_empty()
            && a != b
        {
            continue;
        }

        let cand_tokens = signature_tokens(&candidate.structural_signature);
        if snap_tokens.is_empty() && cand_tokens.is_empty() {
            if snap_act.is_some() && snap_act == cand_act {
                let m = ScreenMatch {
                    screen: candidate.clone(),
                    similarity: 0.90,
                    exact_fingerprint: false,
                };
                if best.as_ref().is_none_or(|b| m.similarity > b.similarity) {
                    best = Some(m);
                }
            }
            continue;
        }

        let intersection = snap_tokens.intersection(&cand_tokens).count() as f64;
        let union = snap_tokens.union(&cand_tokens).count() as f64;
        if union == 0.0 {
            continue;
        }
        let jaccard = intersection / union;
        if jaccard >= STRUCTURAL_MATCH_THRESHOLD
            && best.as_ref().is_none_or(|b| jaccard > b.similarity)
        {
            best = Some(ScreenMatch {
                screen: candidate.clone(),
                similarity: jaccard,
                exact_fingerprint: false,
            });
        }
    }

    best
}

pub fn compute_next_ewma(prev_ewma: f64, sample_count_before: i64, new_duration_ms: i64) -> f64 {
    let sample = new_duration_ms.max(0) as f64;
    if sample_count_before <= 0 || prev_ewma <= 0.0 {
        sample
    } else {
        EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * prev_ewma
    }
}

#[derive(Clone)]
pub struct RecordingService {
    db: DbPool,
    redactor: Redactor,
}

impl RecordingService {
    pub fn new(db: DbPool) -> Self {
        Self {
            db,
            redactor: Redactor::default(),
        }
    }

    pub fn with_redactor(db: DbPool, redactor: Redactor) -> Self {
        Self { db, redactor }
    }

    pub fn db(&self) -> &DbPool {
        &self.db
    }

    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    pub async fn upsert_screen(
        &self,
        snapshot: &ScreenSnapshot,
        user_uuid_id: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Result<RecordedScreen, RecordingError> {
        if snapshot.package_name.trim().is_empty() {
            return Err(RecordingError::Validation(
                "package_name is required for screen snapshot".to_owned(),
            ));
        }
        let clean_snapshot = redact_snapshot(snapshot, &self.redactor, None);
        let snapshot = &clean_snapshot;
        let (fingerprint, structural_signature) = compute_screen_fingerprint(snapshot);
        let existing_for_pkg = self.list_screens(Some(&snapshot.package_name)).await?;

        if let Some(matched) = match_screen(snapshot, &existing_for_pkg) {
            let screen_id = matched.screen.id.clone();
            let elements_json = serde_json::to_value(&snapshot.elements)
                .map_err(|e| RecordingError::Validation(e.to_string()))?;
            self.update_screen_seen(
                &screen_id,
                snapshot.activity_name.as_deref(),
                snapshot.title.as_deref(),
                snapshot.hierarchy_xml.as_deref(),
                &elements_json,
                &snapshot.metadata,
                snapshot.app_version.as_deref(),
                snapshot.android_version.as_deref(),
                snapshot.device_id.as_deref(),
                observed_at,
            )
            .await?;
            return self
                .get_screen(&screen_id)
                .await?
                .ok_or_else(|| RecordingError::NotFound(format!("screen '{screen_id}'")));
        }

        let id = Uuid::new_v4().to_string();
        let elements_val = serde_json::to_value(&snapshot.elements)
            .map_err(|e| RecordingError::Validation(e.to_string()))?;

        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = observed_at.to_rfc3339();
                let elements_str = serde_json::to_string(&elements_val)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                let meta_str = serde_json::to_string(&snapshot.metadata)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    INSERT INTO recorded_screens (
                        id, user_uuid_id, package_name, activity_name, fingerprint,
                        structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                        app_version, android_version, device_id, first_seen_at, last_seen_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&id)
                .bind(user_uuid_id)
                .bind(&snapshot.package_name)
                .bind(&snapshot.activity_name)
                .bind(&fingerprint)
                .bind(&structural_signature)
                .bind(&snapshot.title)
                .bind(&snapshot.hierarchy_xml)
                .bind(&elements_str)
                .bind(&meta_str)
                .bind(&snapshot.app_version)
                .bind(&snapshot.android_version)
                .bind(&snapshot.device_id)
                .bind(&ts)
                .bind(&ts)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO recorded_screens (
                        id, user_uuid_id, package_name, activity_name, fingerprint,
                        structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                        app_version, android_version, device_id, first_seen_at, last_seen_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
                    "#,
                )
                .bind(&id)
                .bind(user_uuid_id)
                .bind(&snapshot.package_name)
                .bind(&snapshot.activity_name)
                .bind(&fingerprint)
                .bind(&structural_signature)
                .bind(&snapshot.title)
                .bind(&snapshot.hierarchy_xml)
                .bind(sqlx::types::Json(&elements_val))
                .bind(sqlx::types::Json(&snapshot.metadata))
                .bind(&snapshot.app_version)
                .bind(&snapshot.android_version)
                .bind(&snapshot.device_id)
                .bind(observed_at)
                .bind(observed_at)
                .execute(pool)
                .await?;
            }
        }

        self.get_screen(&id)
            .await?
            .ok_or_else(|| RecordingError::NotFound(format!("screen '{id}'")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_screen_seen(
        &self,
        screen_id: &str,
        activity_name: Option<&str>,
        title: Option<&str>,
        hierarchy_xml: Option<&str>,
        elements_json: &Value,
        metadata_json: &Value,
        app_version: Option<&str>,
        android_version: Option<&str>,
        device_id: Option<&str>,
        observed_at: DateTime<Utc>,
    ) -> Result<(), RecordingError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let ts = observed_at.to_rfc3339();
                let elements_str = serde_json::to_string(elements_json)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                let meta_str = serde_json::to_string(metadata_json)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    UPDATE recorded_screens
                    SET activity_name = COALESCE(?, activity_name),
                        title = COALESCE(?, title),
                        hierarchy_xml = COALESCE(?, hierarchy_xml),
                        elements_json = ?,
                        metadata_json = ?,
                        app_version = COALESCE(?, app_version),
                        android_version = COALESCE(?, android_version),
                        device_id = COALESCE(?, device_id),
                        last_seen_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(activity_name)
                .bind(title)
                .bind(hierarchy_xml)
                .bind(&elements_str)
                .bind(&meta_str)
                .bind(app_version)
                .bind(android_version)
                .bind(device_id)
                .bind(&ts)
                .bind(screen_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    UPDATE recorded_screens
                    SET activity_name = COALESCE($1, activity_name),
                        title = COALESCE($2, title),
                        hierarchy_xml = COALESCE($3, hierarchy_xml),
                        elements_json = $4,
                        metadata_json = $5,
                        app_version = COALESCE($6, app_version),
                        android_version = COALESCE($7, android_version),
                        device_id = COALESCE($8, device_id),
                        last_seen_at = $9
                    WHERE id = $10
                    "#,
                )
                .bind(activity_name)
                .bind(title)
                .bind(hierarchy_xml)
                .bind(sqlx::types::Json(elements_json))
                .bind(sqlx::types::Json(metadata_json))
                .bind(app_version)
                .bind(android_version)
                .bind(device_id)
                .bind(observed_at)
                .bind(screen_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn get_screen(
        &self,
        screen_id: &str,
    ) -> Result<Option<RecordedScreen>, RecordingError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, package_name, activity_name, fingerprint,
                           structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                           app_version, android_version, device_id, first_seen_at, last_seen_at
                    FROM recorded_screens
                    WHERE id = ?
                    "#,
                )
                .bind(screen_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_screen_sqlite(&r)).transpose()
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, package_name, activity_name, fingerprint,
                           structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                           app_version, android_version, device_id, first_seen_at, last_seen_at
                    FROM recorded_screens
                    WHERE id = $1
                    "#,
                )
                .bind(screen_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_screen_pg(&r)).transpose()
            }
        }
    }

    pub async fn list_screens(
        &self,
        package_name: Option<&str>,
    ) -> Result<Vec<RecordedScreen>, RecordingError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = if let Some(pkg) = package_name {
                    sqlx::query(
                        r#"
                        SELECT id, user_uuid_id, package_name, activity_name, fingerprint,
                               structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                               app_version, android_version, device_id, first_seen_at, last_seen_at
                        FROM recorded_screens
                        WHERE package_name = ?
                        ORDER BY last_seen_at DESC, id ASC
                        "#,
                    )
                    .bind(pkg)
                    .fetch_all(pool)
                    .await?
                } else {
                    sqlx::query(
                        r#"
                        SELECT id, user_uuid_id, package_name, activity_name, fingerprint,
                               structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                               app_version, android_version, device_id, first_seen_at, last_seen_at
                        FROM recorded_screens
                        ORDER BY last_seen_at DESC, id ASC
                        "#,
                    )
                    .fetch_all(pool)
                    .await?
                };
                rows.iter().map(parse_screen_sqlite).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = if let Some(pkg) = package_name {
                    sqlx::query(
                        r#"
                        SELECT id, user_uuid_id, package_name, activity_name, fingerprint,
                               structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                               app_version, android_version, device_id, first_seen_at, last_seen_at
                        FROM recorded_screens
                        WHERE package_name = $1
                        ORDER BY last_seen_at DESC, id ASC
                        "#,
                    )
                    .bind(pkg)
                    .fetch_all(pool)
                    .await?
                } else {
                    sqlx::query(
                        r#"
                        SELECT id, user_uuid_id, package_name, activity_name, fingerprint,
                               structural_signature, title, hierarchy_xml, elements_json, metadata_json,
                               app_version, android_version, device_id, first_seen_at, last_seen_at
                        FROM recorded_screens
                        ORDER BY last_seen_at DESC, id ASC
                        "#,
                    )
                    .fetch_all(pool)
                    .await?
                };
                rows.iter().map(parse_screen_pg).collect()
            }
        }
    }

    pub async fn list_transitions(
        &self,
        package_name: Option<&str>,
        from_screen_id: Option<&str>,
    ) -> Result<Vec<RecordedTransition>, RecordingError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = match (package_name, from_screen_id) {
                    (Some(pkg), Some(from_id)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            WHERE package_name = ? AND from_screen_id = ?
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .bind(pkg)
                        .bind(from_id)
                        .fetch_all(pool)
                        .await?
                    }
                    (Some(pkg), None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            WHERE package_name = ?
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .bind(pkg)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, Some(from_id)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            WHERE from_screen_id = ?
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .bind(from_id)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .fetch_all(pool)
                        .await?
                    }
                };
                rows.iter().map(parse_transition_sqlite).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = match (package_name, from_screen_id) {
                    (Some(pkg), Some(from_id)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            WHERE package_name = $1 AND from_screen_id = $2
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .bind(pkg)
                        .bind(from_id)
                        .fetch_all(pool)
                        .await?
                    }
                    (Some(pkg), None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            WHERE package_name = $1
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .bind(pkg)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, Some(from_id)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            WHERE from_screen_id = $1
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .bind(from_id)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                                   action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                                   success_count, failure_count, unknown_count, wrong_screen_count,
                                   avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                                   last_app_version, last_android_version, last_device_id,
                                   last_outcome_kind, last_used_at, created_at, updated_at
                            FROM recorded_transitions
                            ORDER BY updated_at DESC, id ASC
                            "#,
                        )
                        .fetch_all(pool)
                        .await?
                    }
                };
                rows.iter().map(parse_transition_pg).collect()
            }
        }
    }

    pub async fn get_transition(
        &self,
        transition_id: &str,
    ) -> Result<Option<RecordedTransition>, RecordingError> {
        match &self.db {
            DbPool::Sqlite(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                           action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                           success_count, failure_count, unknown_count, wrong_screen_count,
                           avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                           last_app_version, last_android_version, last_device_id,
                           last_outcome_kind, last_used_at, created_at, updated_at
                    FROM recorded_transitions
                    WHERE id = ?
                    "#,
                )
                .bind(transition_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_transition_sqlite(&r)).transpose()
            }
            DbPool::Postgres(pool) => {
                let row = sqlx::query(
                    r#"
                    SELECT id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                           action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                           success_count, failure_count, unknown_count, wrong_screen_count,
                           avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                           last_app_version, last_android_version, last_device_id,
                           last_outcome_kind, last_used_at, created_at, updated_at
                    FROM recorded_transitions
                    WHERE id = $1
                    "#,
                )
                .bind(transition_id)
                .fetch_optional(pool)
                .await?;
                row.map(|r| parse_transition_pg(&r)).transpose()
            }
        }
    }

    pub async fn list_observations(
        &self,
        package_name: Option<&str>,
        transition_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ActionObservation>, RecordingError> {
        let cap = limit.clamp(1, 500) as i64;
        match &self.db {
            DbPool::Sqlite(pool) => {
                let rows = match (package_name, transition_id) {
                    (Some(pkg), Some(tid)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            WHERE package_name = ? AND transition_id = ?
                            ORDER BY observed_at DESC, id ASC
                            LIMIT ?
                            "#,
                        )
                        .bind(pkg)
                        .bind(tid)
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                    (Some(pkg), None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            WHERE package_name = ?
                            ORDER BY observed_at DESC, id ASC
                            LIMIT ?
                            "#,
                        )
                        .bind(pkg)
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, Some(tid)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            WHERE transition_id = ?
                            ORDER BY observed_at DESC, id ASC
                            LIMIT ?
                            "#,
                        )
                        .bind(tid)
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            ORDER BY observed_at DESC, id ASC
                            LIMIT ?
                            "#,
                        )
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                };
                rows.iter().map(parse_observation_sqlite).collect()
            }
            DbPool::Postgres(pool) => {
                let rows = match (package_name, transition_id) {
                    (Some(pkg), Some(tid)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            WHERE package_name = $1 AND transition_id = $2
                            ORDER BY observed_at DESC, id ASC
                            LIMIT $3
                            "#,
                        )
                        .bind(pkg)
                        .bind(tid)
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                    (Some(pkg), None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            WHERE package_name = $1
                            ORDER BY observed_at DESC, id ASC
                            LIMIT $2
                            "#,
                        )
                        .bind(pkg)
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, Some(tid)) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            WHERE transition_id = $1
                            ORDER BY observed_at DESC, id ASC
                            LIMIT $2
                            "#,
                        )
                        .bind(tid)
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                    (None, None) => {
                        sqlx::query(
                            r#"
                            SELECT id, user_uuid_id, run_id, device_id, package_name,
                                   app_version, android_version, from_screen_id, to_screen_id,
                                   expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                                   action_type, selector_json, action_payload_json, outcome_kind,
                                   duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                                   observed_at, created_at
                            FROM action_observations
                            ORDER BY observed_at DESC, id ASC
                            LIMIT $1
                            "#,
                        )
                        .bind(cap)
                        .fetch_all(pool)
                        .await?
                    }
                };
                rows.iter().map(parse_observation_pg).collect()
            }
        }
    }

    pub async fn record_observation(
        &self,
        obs: &ScreenObservation,
    ) -> Result<RecordObservationResult, RecordingError> {
        self.record_observation_with_secrets(obs, &[]).await
    }

    pub async fn record_observation_with_secrets(
        &self,
        obs: &ScreenObservation,
        extra_secrets: &[String],
    ) -> Result<RecordObservationResult, RecordingError> {
        if obs.package_name.trim().is_empty() {
            return Err(RecordingError::Validation(
                "package_name is required".to_owned(),
            ));
        }
        if obs.action_type.trim().is_empty() {
            return Err(RecordingError::Validation(
                "action_type is required".to_owned(),
            ));
        }

        let extra_redactor = if extra_secrets.is_empty() {
            None
        } else {
            Some(Redactor::from_secrets(extra_secrets.to_vec()))
        };

        let mut sanitized_obs = obs.clone();
        sanitized_obs.selector = redact_json_value(
            &sanitized_obs.selector,
            &self.redactor,
            extra_redactor.as_ref(),
        );
        sanitized_obs.action_payload = redact_json_value(
            &sanitized_obs.action_payload,
            &self.redactor,
            extra_redactor.as_ref(),
        );
        sanitized_obs.context = redact_json_value(
            &sanitized_obs.context,
            &self.redactor,
            extra_redactor.as_ref(),
        );
        sanitized_obs.from_screen = sanitized_obs
            .from_screen
            .as_ref()
            .map(|s| redact_snapshot(s, &self.redactor, extra_redactor.as_ref()));
        sanitized_obs.to_screen = sanitized_obs
            .to_screen
            .as_ref()
            .map(|s| redact_snapshot(s, &self.redactor, extra_redactor.as_ref()));
        let obs = &sanitized_obs;

        let observed_at = obs.observed_at.unwrap_or_else(Utc::now);
        let created_at = Utc::now();

        let from_screen = if let Some(id) = obs.from_screen_id.as_deref() {
            self.get_screen(id).await?
        } else if let Some(snap) = &obs.from_screen {
            let mut snap = snap.clone();
            if snap.app_version.is_none() {
                snap.app_version = obs.app_version.clone();
            }
            if snap.android_version.is_none() {
                snap.android_version = obs.android_version.clone();
            }
            if snap.device_id.is_none() {
                snap.device_id = obs.device_id.clone();
            }
            Some(
                self.upsert_screen(&snap, obs.user_uuid_id.as_deref(), observed_at)
                    .await?,
            )
        } else {
            None
        };

        let to_screen = if let Some(id) = obs.to_screen_id.as_deref() {
            self.get_screen(id).await?
        } else if let Some(snap) = &obs.to_screen {
            let mut snap = snap.clone();
            if snap.app_version.is_none() {
                snap.app_version = obs.app_version.clone();
            }
            if snap.android_version.is_none() {
                snap.android_version = obs.android_version.clone();
            }
            if snap.device_id.is_none() {
                snap.device_id = obs.device_id.clone();
            }
            Some(
                self.upsert_screen(&snap, obs.user_uuid_id.as_deref(), observed_at)
                    .await?,
            )
        } else {
            None
        };

        let from_id = from_screen.as_ref().map(|s| s.id.as_str());
        let to_id = to_screen.as_ref().map(|s| s.id.as_str());
        let target_edge_to_id = match obs.outcome_kind {
            ActionOutcomeKind::ConfirmedArrival | ActionOutcomeKind::CommandSent => {
                to_id.or(obs.expected_screen_id.as_deref())
            }
            ActionOutcomeKind::WrongScreen | ActionOutcomeKind::Unknown => {
                obs.expected_screen_id.as_deref()
            }
        };

        let transition = self
            .upsert_or_update_transition(obs, from_id, target_edge_to_id, observed_at, created_at)
            .await?;

        let obs_id = obs.id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
        let from_fp = from_screen.as_ref().map(|s| s.fingerprint.clone());
        let to_fp = to_screen.as_ref().map(|s| s.fingerprint.clone());
        let transition_id = transition.as_ref().map(|t| t.id.clone());

        self.insert_action_observation(
            &obs_id,
            obs,
            from_id,
            to_id,
            transition_id.as_deref(),
            from_fp.as_deref(),
            to_fp.as_deref(),
            observed_at,
            created_at,
        )
        .await?;

        let saved_obs = ActionObservation {
            id: obs_id,
            user_uuid_id: obs.user_uuid_id.clone(),
            run_id: obs.run_id.clone(),
            device_id: obs.device_id.clone(),
            package_name: obs.package_name.clone(),
            app_version: obs.app_version.clone(),
            android_version: obs.android_version.clone(),
            from_screen_id: from_id.map(ToOwned::to_owned),
            to_screen_id: to_id.map(ToOwned::to_owned),
            expected_screen_id: obs.expected_screen_id.clone(),
            transition_id,
            from_fingerprint: from_fp,
            to_fingerprint: to_fp,
            action_type: obs.action_type.clone(),
            selector: obs.selector.clone(),
            action_payload: obs.action_payload.clone(),
            outcome_kind: obs.outcome_kind,
            duration_ms: obs.duration_ms,
            recovery_ms: obs.recovery_ms,
            repeatable: obs.repeatable,
            is_dangerous: obs.is_dangerous,
            context: obs.context.clone(),
            observed_at,
            created_at,
        };

        Ok(RecordObservationResult {
            observation: saved_obs,
            from_screen,
            to_screen,
            transition,
        })
    }

    async fn upsert_or_update_transition(
        &self,
        obs: &ScreenObservation,
        from_screen_id: Option<&str>,
        target_to_screen_id: Option<&str>,
        observed_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<RecordedTransition>, RecordingError> {
        let existing = if let Some(tid) = obs.transition_id.as_deref() {
            self.get_transition(tid).await?
        } else if let Some(from_id) = from_screen_id {
            let candidates = self
                .list_transitions(Some(&obs.package_name), Some(from_id))
                .await?;
            candidates.into_iter().find(|t| {
                t.action_type == obs.action_type
                    && t.selector == obs.selector
                    && target_to_screen_id
                        .map(|target| t.to_screen_id == target)
                        .unwrap_or(true)
            })
        } else {
            None
        };

        if let Some(prev) = existing {
            let prev_total = prev.success_count + prev.failure_count;
            let mut success_count = prev.success_count;
            let mut failure_count = prev.failure_count;
            let mut unknown_count = prev.unknown_count;
            let mut wrong_screen_count = prev.wrong_screen_count;
            let mut recovery_ms_avg = prev.recovery_ms_avg;

            match obs.outcome_kind {
                ActionOutcomeKind::ConfirmedArrival => {
                    success_count += 1;
                }
                ActionOutcomeKind::WrongScreen => {
                    let prev_failures = failure_count.max(0) as f64;
                    failure_count += 1;
                    wrong_screen_count += 1;
                    recovery_ms_avg = (prev.recovery_ms_avg * prev_failures
                        + obs.recovery_ms.max(0) as f64)
                        / (failure_count as f64);
                }
                ActionOutcomeKind::Unknown => {
                    let prev_failures = failure_count.max(0) as f64;
                    failure_count += 1;
                    unknown_count += 1;
                    recovery_ms_avg = (prev.recovery_ms_avg * prev_failures
                        + obs.recovery_ms.max(0) as f64)
                        / (failure_count as f64);
                }
                ActionOutcomeKind::CommandSent => {}
            }

            let ewma_duration_ms =
                compute_next_ewma(prev.ewma_duration_ms, prev_total, obs.duration_ms);
            let avg_duration_ms = ewma_duration_ms.round() as i64;

            self.update_transition_stats(
                &prev.id,
                success_count,
                failure_count,
                unknown_count,
                wrong_screen_count,
                avg_duration_ms,
                ewma_duration_ms,
                recovery_ms_avg,
                obs.repeatable,
                obs.is_dangerous,
                obs.is_relaunch || prev.is_relaunch,
                obs.app_version.as_deref(),
                obs.android_version.as_deref(),
                obs.device_id.as_deref(),
                obs.outcome_kind,
                observed_at,
                now,
            )
            .await?;

            return self.get_transition(&prev.id).await;
        }

        let (Some(from_id), Some(to_id)) = (from_screen_id, target_to_screen_id) else {
            return Ok(None);
        };

        let id = Uuid::new_v4().to_string();
        let (success_count, failure_count, unknown_count, wrong_screen_count, recovery_ms_avg) =
            match obs.outcome_kind {
                ActionOutcomeKind::ConfirmedArrival => (1_i64, 0_i64, 0_i64, 0_i64, 0.0_f64),
                ActionOutcomeKind::WrongScreen => {
                    (0_i64, 1_i64, 0_i64, 1_i64, obs.recovery_ms.max(0) as f64)
                }
                ActionOutcomeKind::Unknown => {
                    (0_i64, 1_i64, 1_i64, 0_i64, obs.recovery_ms.max(0) as f64)
                }
                ActionOutcomeKind::CommandSent => (0_i64, 0_i64, 0_i64, 0_i64, 0.0_f64),
            };
        let ewma_duration_ms = obs.duration_ms.max(0) as f64;
        let avg_duration_ms = obs.duration_ms.max(0);
        let outcome_str = obs.outcome_kind.as_str();

        match &self.db {
            DbPool::Sqlite(pool) => {
                let sel_str = serde_json::to_string(&obs.selector)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                let obs_ts = observed_at.to_rfc3339();
                let now_ts = now.to_rfc3339();
                sqlx::query(
                    r#"
                    INSERT INTO recorded_transitions (
                        id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                        action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                        success_count, failure_count, unknown_count, wrong_screen_count,
                        avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                        last_app_version, last_android_version, last_device_id,
                        last_outcome_kind, last_used_at, created_at, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&id)
                .bind(&obs.user_uuid_id)
                .bind(&obs.package_name)
                .bind(from_id)
                .bind(to_id)
                .bind(&obs.action_type)
                .bind(&sel_str)
                .bind(if obs.is_dangerous { 1_i64 } else { 0_i64 })
                .bind(if obs.repeatable { 1_i64 } else { 0_i64 })
                .bind(if obs.is_relaunch { 1_i64 } else { 0_i64 })
                .bind(success_count)
                .bind(failure_count)
                .bind(unknown_count)
                .bind(wrong_screen_count)
                .bind(avg_duration_ms)
                .bind(ewma_duration_ms)
                .bind(recovery_ms_avg)
                .bind(&obs.app_version)
                .bind(&obs.android_version)
                .bind(&obs.device_id)
                .bind(outcome_str)
                .bind(&obs_ts)
                .bind(&now_ts)
                .bind(&now_ts)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO recorded_transitions (
                        id, user_uuid_id, package_name, from_screen_id, to_screen_id,
                        action_type, selector_json, is_dangerous, repeatable, is_relaunch,
                        success_count, failure_count, unknown_count, wrong_screen_count,
                        avg_duration_ms, ewma_duration_ms, recovery_ms_avg,
                        last_app_version, last_android_version, last_device_id,
                        last_outcome_kind, last_used_at, created_at, updated_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24)
                    "#,
                )
                .bind(&id)
                .bind(&obs.user_uuid_id)
                .bind(&obs.package_name)
                .bind(from_id)
                .bind(to_id)
                .bind(&obs.action_type)
                .bind(sqlx::types::Json(&obs.selector))
                .bind(obs.is_dangerous)
                .bind(obs.repeatable)
                .bind(obs.is_relaunch)
                .bind(success_count as i32)
                .bind(failure_count as i32)
                .bind(unknown_count as i32)
                .bind(wrong_screen_count as i32)
                .bind(avg_duration_ms as i32)
                .bind(ewma_duration_ms)
                .bind(recovery_ms_avg)
                .bind(&obs.app_version)
                .bind(&obs.android_version)
                .bind(&obs.device_id)
                .bind(outcome_str)
                .bind(observed_at)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
            }
        }

        self.get_transition(&id).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_transition_stats(
        &self,
        transition_id: &str,
        success_count: i64,
        failure_count: i64,
        unknown_count: i64,
        wrong_screen_count: i64,
        avg_duration_ms: i64,
        ewma_duration_ms: f64,
        recovery_ms_avg: f64,
        repeatable: bool,
        is_dangerous: bool,
        is_relaunch: bool,
        last_app_version: Option<&str>,
        last_android_version: Option<&str>,
        last_device_id: Option<&str>,
        last_outcome_kind: ActionOutcomeKind,
        observed_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), RecordingError> {
        let outcome_str = last_outcome_kind.as_str();
        match &self.db {
            DbPool::Sqlite(pool) => {
                let obs_ts = observed_at.to_rfc3339();
                let now_ts = now.to_rfc3339();
                sqlx::query(
                    r#"
                    UPDATE recorded_transitions
                    SET success_count = ?,
                        failure_count = ?,
                        unknown_count = ?,
                        wrong_screen_count = ?,
                        avg_duration_ms = ?,
                        ewma_duration_ms = ?,
                        recovery_ms_avg = ?,
                        repeatable = ?,
                        is_dangerous = ?,
                        is_relaunch = ?,
                        last_app_version = COALESCE(?, last_app_version),
                        last_android_version = COALESCE(?, last_android_version),
                        last_device_id = COALESCE(?, last_device_id),
                        last_outcome_kind = ?,
                        last_used_at = ?,
                        updated_at = ?
                    WHERE id = ?
                    "#,
                )
                .bind(success_count)
                .bind(failure_count)
                .bind(unknown_count)
                .bind(wrong_screen_count)
                .bind(avg_duration_ms)
                .bind(ewma_duration_ms)
                .bind(recovery_ms_avg)
                .bind(if repeatable { 1_i64 } else { 0_i64 })
                .bind(if is_dangerous { 1_i64 } else { 0_i64 })
                .bind(if is_relaunch { 1_i64 } else { 0_i64 })
                .bind(last_app_version)
                .bind(last_android_version)
                .bind(last_device_id)
                .bind(outcome_str)
                .bind(&obs_ts)
                .bind(&now_ts)
                .bind(transition_id)
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    UPDATE recorded_transitions
                    SET success_count = $1,
                        failure_count = $2,
                        unknown_count = $3,
                        wrong_screen_count = $4,
                        avg_duration_ms = $5,
                        ewma_duration_ms = $6,
                        recovery_ms_avg = $7,
                        repeatable = $8,
                        is_dangerous = $9,
                        is_relaunch = $10,
                        last_app_version = COALESCE($11, last_app_version),
                        last_android_version = COALESCE($12, last_android_version),
                        last_device_id = COALESCE($13, last_device_id),
                        last_outcome_kind = $14,
                        last_used_at = $15,
                        updated_at = $16
                    WHERE id = $17
                    "#,
                )
                .bind(success_count as i32)
                .bind(failure_count as i32)
                .bind(unknown_count as i32)
                .bind(wrong_screen_count as i32)
                .bind(avg_duration_ms as i32)
                .bind(ewma_duration_ms)
                .bind(recovery_ms_avg)
                .bind(repeatable)
                .bind(is_dangerous)
                .bind(is_relaunch)
                .bind(last_app_version)
                .bind(last_android_version)
                .bind(last_device_id)
                .bind(outcome_str)
                .bind(observed_at)
                .bind(now)
                .bind(transition_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_action_observation(
        &self,
        id: &str,
        obs: &ScreenObservation,
        from_screen_id: Option<&str>,
        to_screen_id: Option<&str>,
        transition_id: Option<&str>,
        from_fingerprint: Option<&str>,
        to_fingerprint: Option<&str>,
        observed_at: DateTime<Utc>,
        created_at: DateTime<Utc>,
    ) -> Result<(), RecordingError> {
        let outcome_str = obs.outcome_kind.as_str();
        match &self.db {
            DbPool::Sqlite(pool) => {
                let sel_str = serde_json::to_string(&obs.selector)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                let payload_str = serde_json::to_string(&obs.action_payload)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                let ctx_str = serde_json::to_string(&obs.context)
                    .map_err(|e| RecordingError::Validation(e.to_string()))?;
                sqlx::query(
                    r#"
                    INSERT INTO action_observations (
                        id, user_uuid_id, run_id, device_id, package_name,
                        app_version, android_version, from_screen_id, to_screen_id,
                        expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                        action_type, selector_json, action_payload_json, outcome_kind,
                        duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                        observed_at, created_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(id)
                .bind(&obs.user_uuid_id)
                .bind(&obs.run_id)
                .bind(&obs.device_id)
                .bind(&obs.package_name)
                .bind(&obs.app_version)
                .bind(&obs.android_version)
                .bind(from_screen_id)
                .bind(to_screen_id)
                .bind(&obs.expected_screen_id)
                .bind(transition_id)
                .bind(from_fingerprint)
                .bind(to_fingerprint)
                .bind(&obs.action_type)
                .bind(&sel_str)
                .bind(&payload_str)
                .bind(outcome_str)
                .bind(obs.duration_ms)
                .bind(obs.recovery_ms)
                .bind(if obs.repeatable { 1_i64 } else { 0_i64 })
                .bind(if obs.is_dangerous { 1_i64 } else { 0_i64 })
                .bind(&ctx_str)
                .bind(observed_at.to_rfc3339())
                .bind(created_at.to_rfc3339())
                .execute(pool)
                .await?;
            }
            DbPool::Postgres(pool) => {
                sqlx::query(
                    r#"
                    INSERT INTO action_observations (
                        id, user_uuid_id, run_id, device_id, package_name,
                        app_version, android_version, from_screen_id, to_screen_id,
                        expected_screen_id, transition_id, from_fingerprint, to_fingerprint,
                        action_type, selector_json, action_payload_json, outcome_kind,
                        duration_ms, recovery_ms, repeatable, is_dangerous, context_json,
                        observed_at, created_at
                    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24)
                    "#,
                )
                .bind(id)
                .bind(&obs.user_uuid_id)
                .bind(&obs.run_id)
                .bind(&obs.device_id)
                .bind(&obs.package_name)
                .bind(&obs.app_version)
                .bind(&obs.android_version)
                .bind(from_screen_id)
                .bind(to_screen_id)
                .bind(&obs.expected_screen_id)
                .bind(transition_id)
                .bind(from_fingerprint)
                .bind(to_fingerprint)
                .bind(&obs.action_type)
                .bind(sqlx::types::Json(&obs.selector))
                .bind(sqlx::types::Json(&obs.action_payload))
                .bind(outcome_str)
                .bind(obs.duration_ms)
                .bind(obs.recovery_ms)
                .bind(obs.repeatable)
                .bind(obs.is_dangerous)
                .bind(sqlx::types::Json(&obs.context))
                .bind(observed_at)
                .bind(created_at)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }
}

fn parse_rfc3339(raw: &str) -> Result<DateTime<Utc>, RecordingError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| RecordingError::Database(format!("invalid timestamp '{raw}': {e}")))
}

fn parse_screen_sqlite(row: &sqlx::sqlite::SqliteRow) -> Result<RecordedScreen, RecordingError> {
    let elements_str: String = row.try_get("elements_json")?;
    let meta_str: String = row.try_get("metadata_json")?;
    let first_str: String = row.try_get("first_seen_at")?;
    let last_str: String = row.try_get("last_seen_at")?;

    Ok(RecordedScreen {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        package_name: row.try_get("package_name")?,
        activity_name: row.try_get("activity_name")?,
        fingerprint: row.try_get("fingerprint")?,
        structural_signature: row.try_get("structural_signature")?,
        title: row.try_get("title")?,
        hierarchy_xml: row.try_get("hierarchy_xml")?,
        elements: serde_json::from_str(&elements_str).unwrap_or_default(),
        metadata: serde_json::from_str(&meta_str)
            .unwrap_or_else(|_| Value::Object(Default::default())),
        app_version: row.try_get("app_version")?,
        android_version: row.try_get("android_version")?,
        device_id: row.try_get("device_id")?,
        first_seen_at: parse_rfc3339(&first_str)?,
        last_seen_at: parse_rfc3339(&last_str)?,
    })
}

fn parse_screen_pg(row: &sqlx::postgres::PgRow) -> Result<RecordedScreen, RecordingError> {
    let elements_val: sqlx::types::Json<Value> = row.try_get("elements_json")?;
    let meta_val: sqlx::types::Json<Value> = row.try_get("metadata_json")?;

    Ok(RecordedScreen {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        package_name: row.try_get("package_name")?,
        activity_name: row.try_get("activity_name")?,
        fingerprint: row.try_get("fingerprint")?,
        structural_signature: row.try_get("structural_signature")?,
        title: row.try_get("title")?,
        hierarchy_xml: row.try_get("hierarchy_xml")?,
        elements: serde_json::from_value(elements_val.0).unwrap_or_default(),
        metadata: meta_val.0,
        app_version: row.try_get("app_version")?,
        android_version: row.try_get("android_version")?,
        device_id: row.try_get("device_id")?,
        first_seen_at: row.try_get("first_seen_at")?,
        last_seen_at: row.try_get("last_seen_at")?,
    })
}

fn parse_transition_sqlite(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<RecordedTransition, RecordingError> {
    let selector_str: String = row.try_get("selector_json")?;
    let last_used: Option<String> = row.try_get("last_used_at")?;
    let created: String = row.try_get("created_at")?;
    let updated: String = row.try_get("updated_at")?;
    let outcome_raw: Option<String> = row.try_get("last_outcome_kind")?;

    Ok(RecordedTransition {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        package_name: row.try_get("package_name")?,
        from_screen_id: row.try_get("from_screen_id")?,
        to_screen_id: row.try_get("to_screen_id")?,
        action_type: row.try_get("action_type")?,
        selector: serde_json::from_str(&selector_str)
            .unwrap_or_else(|_| Value::Object(Default::default())),
        is_dangerous: row.try_get::<i64, _>("is_dangerous")? != 0,
        repeatable: row.try_get::<i64, _>("repeatable")? != 0,
        is_relaunch: row.try_get::<i64, _>("is_relaunch")? != 0,
        success_count: row.try_get("success_count")?,
        failure_count: row.try_get("failure_count")?,
        unknown_count: row.try_get("unknown_count")?,
        wrong_screen_count: row.try_get("wrong_screen_count")?,
        avg_duration_ms: row.try_get("avg_duration_ms")?,
        ewma_duration_ms: row.try_get("ewma_duration_ms")?,
        recovery_ms_avg: row.try_get("recovery_ms_avg")?,
        last_app_version: row.try_get("last_app_version")?,
        last_android_version: row.try_get("last_android_version")?,
        last_device_id: row.try_get("last_device_id")?,
        last_outcome_kind: outcome_raw.and_then(|s| s.parse().ok()),
        last_used_at: last_used.as_deref().map(parse_rfc3339).transpose()?,
        created_at: parse_rfc3339(&created)?,
        updated_at: parse_rfc3339(&updated)?,
    })
}

fn parse_transition_pg(row: &sqlx::postgres::PgRow) -> Result<RecordedTransition, RecordingError> {
    let selector_val: sqlx::types::Json<Value> = row.try_get("selector_json")?;
    let outcome_raw: Option<String> = row.try_get("last_outcome_kind")?;

    Ok(RecordedTransition {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        package_name: row.try_get("package_name")?,
        from_screen_id: row.try_get("from_screen_id")?,
        to_screen_id: row.try_get("to_screen_id")?,
        action_type: row.try_get("action_type")?,
        selector: selector_val.0,
        is_dangerous: row.try_get("is_dangerous")?,
        repeatable: row.try_get("repeatable")?,
        is_relaunch: row.try_get("is_relaunch")?,
        success_count: row.try_get::<i32, _>("success_count")? as i64,
        failure_count: row.try_get::<i32, _>("failure_count")? as i64,
        unknown_count: row.try_get::<i32, _>("unknown_count")? as i64,
        wrong_screen_count: row.try_get::<i32, _>("wrong_screen_count")? as i64,
        avg_duration_ms: row.try_get::<i32, _>("avg_duration_ms")? as i64,
        ewma_duration_ms: row.try_get("ewma_duration_ms")?,
        recovery_ms_avg: row.try_get("recovery_ms_avg")?,
        last_app_version: row.try_get("last_app_version")?,
        last_android_version: row.try_get("last_android_version")?,
        last_device_id: row.try_get("last_device_id")?,
        last_outcome_kind: outcome_raw.and_then(|s| s.parse().ok()),
        last_used_at: row.try_get("last_used_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn parse_observation_sqlite(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<ActionObservation, RecordingError> {
    let sel_str: String = row.try_get("selector_json")?;
    let payload_str: String = row.try_get("action_payload_json")?;
    let ctx_str: String = row.try_get("context_json")?;
    let outcome_raw: String = row.try_get("outcome_kind")?;
    let observed_raw: String = row.try_get("observed_at")?;
    let created_raw: String = row.try_get("created_at")?;

    Ok(ActionObservation {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        run_id: row.try_get("run_id")?,
        device_id: row.try_get("device_id")?,
        package_name: row.try_get("package_name")?,
        app_version: row.try_get("app_version")?,
        android_version: row.try_get("android_version")?,
        from_screen_id: row.try_get("from_screen_id")?,
        to_screen_id: row.try_get("to_screen_id")?,
        expected_screen_id: row.try_get("expected_screen_id")?,
        transition_id: row.try_get("transition_id")?,
        from_fingerprint: row.try_get("from_fingerprint")?,
        to_fingerprint: row.try_get("to_fingerprint")?,
        action_type: row.try_get("action_type")?,
        selector: serde_json::from_str(&sel_str)
            .unwrap_or_else(|_| Value::Object(Default::default())),
        action_payload: serde_json::from_str(&payload_str)
            .unwrap_or_else(|_| Value::Object(Default::default())),
        outcome_kind: outcome_raw.parse().map_err(RecordingError::Database)?,
        duration_ms: row.try_get("duration_ms")?,
        recovery_ms: row.try_get("recovery_ms")?,
        repeatable: row.try_get::<i64, _>("repeatable")? != 0,
        is_dangerous: row.try_get::<i64, _>("is_dangerous")? != 0,
        context: serde_json::from_str(&ctx_str)
            .unwrap_or_else(|_| Value::Object(Default::default())),
        observed_at: parse_rfc3339(&observed_raw)?,
        created_at: parse_rfc3339(&created_raw)?,
    })
}

fn parse_observation_pg(row: &sqlx::postgres::PgRow) -> Result<ActionObservation, RecordingError> {
    let sel_val: sqlx::types::Json<Value> = row.try_get("selector_json")?;
    let payload_val: sqlx::types::Json<Value> = row.try_get("action_payload_json")?;
    let ctx_val: sqlx::types::Json<Value> = row.try_get("context_json")?;
    let outcome_raw: String = row.try_get("outcome_kind")?;

    Ok(ActionObservation {
        id: row.try_get("id")?,
        user_uuid_id: row.try_get("user_uuid_id")?,
        run_id: row.try_get("run_id")?,
        device_id: row.try_get("device_id")?,
        package_name: row.try_get("package_name")?,
        app_version: row.try_get("app_version")?,
        android_version: row.try_get("android_version")?,
        from_screen_id: row.try_get("from_screen_id")?,
        to_screen_id: row.try_get("to_screen_id")?,
        expected_screen_id: row.try_get("expected_screen_id")?,
        transition_id: row.try_get("transition_id")?,
        from_fingerprint: row.try_get("from_fingerprint")?,
        to_fingerprint: row.try_get("to_fingerprint")?,
        action_type: row.try_get("action_type")?,
        selector: sel_val.0,
        action_payload: payload_val.0,
        outcome_kind: outcome_raw.parse().map_err(RecordingError::Database)?,
        duration_ms: row.try_get("duration_ms")?,
        recovery_ms: row.try_get("recovery_ms")?,
        repeatable: row.try_get("repeatable")?,
        is_dangerous: row.try_get("is_dangerous")?,
        context: ctx_val.0,
        observed_at: row.try_get("observed_at")?,
        created_at: row.try_get("created_at")?,
    })
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "token",
        "authorization",
        "cookie",
        "csrf",
        "api_key",
        "service_key",
        "pairing_code",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

pub fn redact_text_preserving_lines(
    raw: &str,
    base: &Redactor,
    extra: Option<&Redactor>,
) -> String {
    let lines: Vec<String> = raw
        .split('\n')
        .map(|line| {
            let step1 = base.clean(line);
            if let Some(ex) = extra {
                ex.clean(&step1)
            } else {
                step1
            }
        })
        .collect();
    lines.join("\n")
}

pub fn redact_json_value(value: &Value, base: &Redactor, extra: Option<&Redactor>) -> Value {
    match value {
        Value::String(s) => {
            let step1 = base.clean(s);
            let step2 = if let Some(ex) = extra {
                ex.clean(&step1)
            } else {
                step1
            };
            Value::String(step2)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| redact_json_value(v, base, extra))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if is_sensitive_key(k) && !v.is_null() {
                    out.insert(k.clone(), Value::String("[redacted]".to_owned()));
                } else {
                    out.insert(k.clone(), redact_json_value(v, base, extra));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn redact_snapshot(
    snap: &ScreenSnapshot,
    base: &Redactor,
    extra: Option<&Redactor>,
) -> ScreenSnapshot {
    let mut out = snap.clone();
    out.title = out
        .title
        .as_deref()
        .map(|t| redact_text_preserving_lines(t, base, extra));
    out.hierarchy_xml = out
        .hierarchy_xml
        .as_deref()
        .map(|xml| redact_text_preserving_lines(xml, base, extra));
    out.elements = out
        .elements
        .into_iter()
        .map(|mut el| {
            el.text = el
                .text
                .as_deref()
                .map(|t| redact_text_preserving_lines(t, base, extra));
            el.content_desc = el
                .content_desc
                .as_deref()
                .map(|t| redact_text_preserving_lines(t, base, extra));
            el
        })
        .collect();
    out.metadata = redact_json_value(&out.metadata, base, extra);
    out
}
