//! Read-only views of external automation. The queries deliberately select telemetry
//! fields instead of serializing driver request bodies, UI trees or screenshots.
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio_stream::wrappers::ReceiverStream;

use crate::core::logs::Redactor;
use crate::dal::local::db::{DbDialect, DbPool};
use crate::domain::services::recording::redact_json_value;

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filters {
    pub run_id: Option<String>,
    pub flow_id: Option<String>,
    pub device_id: Option<String>,
    pub platform: Option<String>,
    pub package_name: Option<String>,
    pub action_type: Option<String>,
    pub success: Option<bool>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}
impl Filters {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.since.zip(self.until).is_some_and(|(a, b)| a > b) {
            return Err("since must precede until");
        }
        if self.limit.is_some_and(|n| !(1..=500).contains(&n)) {
            return Err("limit must be between 1 and 500");
        }
        for value in [
            &self.run_id,
            &self.flow_id,
            &self.device_id,
            &self.platform,
            &self.package_name,
            &self.action_type,
        ]
        .into_iter()
        .flatten()
        {
            if value.is_empty() || value.len() > 1024 {
                return Err("Filter values must contain 1 to 1024 bytes");
            }
        }
        Ok(())
    }
    fn params(&self, owner: Option<&str>) -> Vec<String> {
        vec![
            owner.unwrap_or("").into(),
            self.run_id.clone().unwrap_or_default(),
            self.flow_id.clone().unwrap_or_default(),
            self.device_id.clone().unwrap_or_default(),
            self.platform.clone().unwrap_or_default(),
            self.package_name.clone().unwrap_or_default(),
            self.action_type.clone().unwrap_or_default(),
            self.success
                .map(|v| if v { "completed" } else { "failed" }.into())
                .unwrap_or_default(),
            self.since.map(|v| v.to_rfc3339()).unwrap_or_default(),
            self.until.map(|v| v.to_rfc3339()).unwrap_or_default(),
        ]
    }
}

struct Sql {
    pg: bool,
}
impl Sql {
    fn param(&self, i: usize) -> String {
        if self.pg {
            format!("${i}")
        } else {
            format!("?{i}")
        }
    }
    fn field(&self, col: &str, key: &str) -> String {
        if self.pg {
            format!("({col}->>'{key}')")
        } else {
            format!("json_extract({col},'$.{key}')")
        }
    }
    fn time_filter(&self, col: &str) -> String {
        let (a, b) = (self.param(9), self.param(10));
        let cmp = |p: &str| {
            if self.pg {
                format!("CAST(NULLIF({p},'') AS timestamptz)")
            } else {
                format!("julianday({p})")
            }
        };
        let col = if self.pg {
            col.into()
        } else {
            format!("julianday({col})")
        };
        format!(
            "({a}='' OR {col}>={}) AND ({b}='' OR {col}<={})",
            cmp(&a),
            cmp(&b)
        )
    }
    fn object(&self, fields: &[(&str, &str)]) -> String {
        let function = if self.pg {
            "jsonb_build_object"
        } else {
            "json_object"
        };
        let args = fields
            .iter()
            .map(|(k, v)| format!("'{k}',{v}"))
            .collect::<Vec<_>>()
            .join(",");
        format!("CAST({function}({args}) AS TEXT)")
    }
    fn cte(&self) -> String {
        let p = |i| self.param(i);
        let owner = p(1);
        let scoped = |col: &str, i| format!("({0}='' OR {col}={0})", p(i));
        let intent = |k| self.field("s.intent_json", k);
        let output = |k| self.field("s.output_json", k);
        format!("WITH scoped_runs AS (SELECT * FROM runs WHERE is_external AND COALESCE(user_uuid_id,'')={owner} AND {} AND {}),
        base AS (SELECT s.id AS step_id,s.run_id,r.flow_id,s.device_id,s.step_order,s.step_name,s.screen_id,s.outcome_kind,s.intent_json,s.status,s.duration_ms,s.error_code,s.error_message,
            s.started_at,s.finished_at,s.created_at,{} AS platform,COALESCE({},{}) AS transport_type,
            COALESCE({},{},s.app_package) AS package_name,COALESCE({},s.step_name) AS action_type,
            {} AS from_screen_id,COALESCE({},s.screen_id) AS to_screen_id,{} AS observation_id,COALESCE({},{}) AS snapshot_mode
            FROM run_steps s JOIN scoped_runs r ON r.id=s.run_id),
        actions AS (SELECT * FROM base WHERE {} AND {} AND {} AND {} AND {} AND {})",
            scoped("id",2),scoped("flow_id",3),intent("platform"),output("transport_type"),intent("transport_type"),
            output("package_name"),intent("package_name"),intent("action_type"),output("from_screen_id"),output("to_screen_id"),output("observation_id"),
            output("snapshot_mode"),intent("snapshot_mode"),scoped("device_id",4),scoped("platform",5),scoped("package_name",6),scoped("action_type",7),
            scoped("status",8),self.time_filter("created_at"))
    }
}
impl Sql {
    fn action_document(&self) -> String {
        let metadata = if self.pg {
            "CASE WHEN intent_json->>'redact_input'='true' THEN NULL ELSE intent_json->'metadata' END"
        } else {
            "json(CASE WHEN json_extract(intent_json,'$.redact_input')=1 THEN NULL ELSE intent_json->'metadata' END)"
        };
        let success = if self.pg {
            "CASE status WHEN 'completed' THEN TRUE WHEN 'failed' THEN FALSE END"
        } else {
            "json(CASE status WHEN 'completed' THEN 'true' WHEN 'failed' THEN 'false' END)"
        };
        let mut fields = ACTION_FIELDS.to_vec();
        fields.extend([("success", success), ("metadata", metadata)]);
        self.object(&fields)
    }
}
const ACTION_FIELDS: &[(&str, &str)] = &[
    ("step_id", "step_id"),
    ("step_order", "step_order"),
    ("screen_id", "screen_id"),
    ("outcome_kind", "outcome_kind"),
    ("run_id", "run_id"),
    ("flow_id", "flow_id"),
    ("device_id", "device_id"),
    ("step_name", "step_name"),
    ("action_type", "action_type"),
    ("platform", "platform"),
    ("transport_type", "transport_type"),
    ("package_name", "package_name"),
    ("status", "status"),
    ("duration_ms", "duration_ms"),
    ("from_screen_id", "from_screen_id"),
    ("to_screen_id", "to_screen_id"),
    ("snapshot_mode", "snapshot_mode"),
    ("observation_id", "observation_id"),
    ("error_code", "error_code"),
    ("error_message", "error_message"),
    ("started_at", "started_at"),
    ("finished_at", "finished_at"),
    ("created_at", "created_at"),
];

pub struct Telemetry {
    db: DbPool,
    redactor: Redactor,
}
impl Telemetry {
    pub fn new(db: DbPool, redactor: Redactor) -> Self {
        Self { db, redactor }
    }
    fn sql(&self) -> Sql {
        Sql {
            pg: self.db.dialect() == DbDialect::Postgres,
        }
    }
    async fn rows(&self, sql: &str, args: Vec<String>) -> Result<Vec<Value>, sqlx::Error> {
        macro_rules! fetch {
            ($pool:expr) => {{
                let mut q = sqlx::query_scalar::<_, String>(sql);
                for a in args {
                    q = q.bind(a);
                }
                q.fetch_all($pool).await?
            }};
        }
        let rows = match &self.db {
            DbPool::Sqlite(pool) => fetch!(pool),
            DbPool::Postgres(pool) => fetch!(pool),
        };
        rows.into_iter().map(|s| self.decode(&s)).collect()
    }
    fn decode(&self, s: &str) -> Result<Value, sqlx::Error> {
        let value = serde_json::from_str(s).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        Ok(redact_json_value(&value, &self.redactor, None))
    }
    pub async fn actions(&self, f: &Filters, owner: Option<&str>) -> Result<Value, sqlx::Error> {
        let sql = self.sql();
        let limit = f.limit.unwrap_or(100);
        let offset = f.offset.unwrap_or(0);
        let query = format!(
            "{} SELECT {} FROM actions ORDER BY created_at,step_id LIMIT {limit} OFFSET {offset}",
            sql.cte(),
            sql.action_document()
        );
        let actions = self.rows(&query, f.params(owner)).await?;
        Ok(json!({"actions":actions,"limit":limit,"offset":offset}))
    }

    pub async fn summary(&self, f: &Filters, owner: Option<&str>) -> Result<Value, sqlx::Error> {
        let sql = self.sql();
        let group = "platform,package_name,action_type";
        let fields = sql.object(&[
            ("platform", "platform"),
            ("package_name", "package_name"),
            ("action_type", "action_type"),
            ("kind", "kind"),
            ("label", "label"),
            ("count", "n"),
            ("resolved", "resolved"),
            ("succeeded", "succeeded"),
            ("p50", "p50"),
            ("p95", "p95"),
        ]);
        let query=format!("{}, ranked AS (SELECT *, ROW_NUMBER() OVER(PARTITION BY {group} ORDER BY CASE WHEN duration_ms IS NULL THEN 1 ELSE 0 END,duration_ms,step_id) AS pos,COUNT(duration_ms) OVER(PARTITION BY {group}) AS samples FROM actions),
        totals AS (SELECT {group}, 'total' AS kind, CAST(NULL AS TEXT) AS label,COUNT(*) AS n,
        SUM(CASE WHEN status IN ('completed','failed') THEN 1 ELSE 0 END) AS resolved,
        SUM(CASE WHEN status='completed' THEN 1 ELSE 0 END) AS succeeded,
        MAX(CASE WHEN pos=(samples*50+99)/100 THEN duration_ms END) AS p50,
        MAX(CASE WHEN pos=(samples*95+99)/100 THEN duration_ms END) AS p95 FROM ranked GROUP BY {group}),
        screens AS (SELECT {group},from_screen_id AS label,COUNT(*) AS n FROM actions WHERE status='failed' AND from_screen_id IS NOT NULL GROUP BY {group},from_screen_id),
        top_screens AS (SELECT *,ROW_NUMBER() OVER(PARTITION BY {group} ORDER BY n DESC,label) AS rank FROM screens),
        metrics AS (SELECT * FROM totals UNION ALL SELECT {group},'error',COALESCE(error_code,'unknown'),COUNT(*),NULL,NULL,NULL,NULL FROM actions WHERE status='failed' GROUP BY {group},COALESCE(error_code,'unknown')
        UNION ALL SELECT {group},'screen',label,n,NULL,NULL,NULL,NULL FROM top_screens WHERE rank<=10)
        SELECT {fields} FROM metrics ORDER BY {group},kind,n DESC,label",sql.cte());
        let mut groups = BTreeMap::new();
        for row in self.rows(&query, f.params(owner)).await? {
            let key = (
                row["platform"].as_str().map(str::to_owned),
                row["package_name"].as_str().map(str::to_owned),
                row["action_type"].as_str().map(str::to_owned),
            );
            let group=groups.entry(key).or_insert_with(||json!({"platform":row["platform"],"package_name":row["package_name"],"action_type":row["action_type"],"top_failing_screen_ids":[],"error_breakdown":{}}));
            match row["kind"].as_str() {
                Some("total") => {
                    group["total_count"] = row["count"].clone();
                    let resolved = row["resolved"].as_f64().unwrap_or_default();
                    group["success_rate"] = if resolved > 0. {
                        json!(row["succeeded"].as_f64().unwrap_or_default() / resolved)
                    } else {
                        Value::Null
                    };
                    group["p50_duration_ms"] = row["p50"].clone();
                    group["p95_duration_ms"] = row["p95"].clone();
                }
                Some("error") => {
                    group["error_breakdown"][row["label"].as_str().unwrap_or("unknown")] =
                        row["count"].clone()
                }
                Some("screen") => group["top_failing_screen_ids"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"screen_id":row["label"],"count":row["count"]})),
                _ => unreachable!(),
            }
        }
        Ok(json!({"groups":groups.into_values().collect::<Vec<_>>()}))
    }
    /// A single SELECT gives the export one database snapshot. The channel supplies
    /// backpressure and dropping the HTTP body releases the cursor and connection.
    pub fn export(
        self,
        f: &Filters,
        owner: Option<&str>,
    ) -> ReceiverStream<Result<String, sqlx::Error>> {
        let sql = self.sql();
        let event_time = sql.time_filter("e.created_at");
        let run_time = sql.time_filter("r.created_at");
        let p = sql.param(5);
        let json_value = |v: &str| {
            if sql.pg {
                v.to_owned()
            } else {
                format!("json({v})")
            }
        };
        let run = sql.object(&[
            ("id", "r.id"),
            ("run_id", "r.id"),
            ("flow_id", "r.flow_id"),
            ("inputs", &json_value("r.input_payload_json")),
            ("device_id", "r.device_id"),
            ("status", "r.status"),
            ("trigger_source", "r.trigger_source"),
            ("created_at", "r.created_at"),
            ("started_at", "r.started_at"),
            ("finished_at", "r.finished_at"),
            ("result", &json_value("r.result_json")),
            ("metadata", &json_value("r.metadata_json")),
            ("error_code", "r.error_code"),
            ("error_message", "r.error_message"),
        ]);
        let event = sql.object(&[
            ("id", "e.id"),
            ("run_id", "e.run_id"),
            ("run_step_id", "e.run_step_id"),
            ("event_type", "e.event_type"),
            ("severity", "e.severity"),
            ("message", "e.message"),
            ("payload", &json_value("e.payload_json")),
            ("created_at", "e.created_at"),
        ]);
        let obs = sql.object(&[
            ("id", "o.id"),
            ("run_id", "a.run_id"),
            ("run_step_id", "a.step_id"),
            ("device_id", "o.device_id"),
            ("package_name", "o.package_name"),
            ("action_type", "o.action_type"),
            ("from_screen_id", "o.from_screen_id"),
            ("to_screen_id", "o.to_screen_id"),
            ("outcome_kind", "o.outcome_kind"),
            ("duration_ms", "o.duration_ms"),
            ("observed_at", "o.observed_at"),
        ]);
        let act = sql.action_document();
        let query=format!("{}, relevant_runs AS (SELECT r.* FROM scoped_runs r WHERE EXISTS(SELECT 1 FROM actions a WHERE a.run_id=r.id) OR
           ({p}='' AND ({run_time} OR EXISTS(SELECT 1 FROM run_events e WHERE e.run_id=r.id AND {event_time})))),
           records AS (SELECT 'run' AS kind,{run} AS data FROM relevant_runs r
           UNION ALL SELECT 'step',{act} FROM actions
           UNION ALL SELECT 'event',{event} FROM run_events e JOIN relevant_runs r ON r.id=e.run_id WHERE {event_time} AND (e.run_step_id IS NULL OR EXISTS(SELECT 1 FROM actions a WHERE a.step_id=e.run_step_id AND a.run_id=e.run_id))
           UNION ALL SELECT 'observation',{obs} FROM actions a JOIN action_observations o ON o.id=a.observation_id AND o.run_id=a.run_id WHERE COALESCE(o.user_uuid_id,'')={})
           SELECT kind,data FROM records",sql.cte(),sql.param(1));
        let args = f.params(owner);
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            macro_rules! pump {($pool:expr)=>{{
                let mut q=sqlx::query_as::<_,(String,String)>(&query);
                for arg in args {q=q.bind(arg);}
                let mut cursor=q.fetch($pool);
                loop {
                    let item=tokio::select!{_ = sender.closed()=>return, item=cursor.try_next()=>item};
                    let (kind,data)=match item {Ok(Some(pair))=>pair,Ok(None)=>break,Err(e)=>{let _=sender.send(Err(e)).await;break;}};
                    let result=self.decode(&data).map(|value|format!("{}\n",json!({"type":kind,"data":value})));
                    if sender.send(result).await.is_err(){break;}
                }
            }}}
            match &self.db {
                DbPool::Sqlite(p) => pump!(p),
                DbPool::Postgres(p) => pump!(p),
            }
        });
        ReceiverStream::new(receiver)
    }
}
