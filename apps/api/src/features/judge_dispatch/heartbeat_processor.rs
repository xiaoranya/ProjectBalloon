use project_balloon_contracts::WorkerHeartbeat;
use sqlx::PgPool;

/// Separates PostgreSQL failures from the local serialization/range failures
/// of a heartbeat payload instead of disguising them as `sqlx::Error`.
#[derive(Debug, thiserror::Error)]
pub enum HeartbeatProcessError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Serialization(#[from] serde_json::Error),
}

#[derive(Clone)]
pub struct WorkerHeartbeatProcessor {
    database: PgPool,
}

impl WorkerHeartbeatProcessor {
    #[must_use]
    pub const fn new(database: PgPool) -> Self {
        Self { database }
    }

    pub async fn apply(&self, heartbeat: &WorkerHeartbeat) -> Result<(), HeartbeatProcessError> {
        let languages = serde_json::to_value(&heartbeat.languages)?;
        let runtime_versions = serde_json::to_value(&heartbeat.runtime_versions)?;
        sqlx::query(
            r#"
            INSERT INTO judge_workers (
                worker_id, instance_id, started_at, last_seen_at, capacity, active_tasks,
                languages, runtime_versions, sandbox_runtime, last_message_id, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now())
            ON CONFLICT (worker_id) DO UPDATE SET
                instance_id = EXCLUDED.instance_id,
                started_at = EXCLUDED.started_at,
                last_seen_at = EXCLUDED.last_seen_at,
                capacity = EXCLUDED.capacity,
                active_tasks = EXCLUDED.active_tasks,
                languages = EXCLUDED.languages,
                runtime_versions = EXCLUDED.runtime_versions,
                sandbox_runtime = EXCLUDED.sandbox_runtime,
                last_message_id = EXCLUDED.last_message_id,
                updated_at = now()
            WHERE EXCLUDED.last_seen_at >= judge_workers.last_seen_at
            "#,
        )
        .bind(&heartbeat.worker_id)
        .bind(heartbeat.instance_id)
        .bind(heartbeat.started_at)
        .bind(heartbeat.occurred_at)
        // `capacity`/`active_tasks` are u16 on the wire and integer in the
        // table (P3-059), so a worker reporting above i16::MAX must be stored
        // rather than turned into a failed heartbeat.
        .bind(i32::from(heartbeat.capacity))
        .bind(i32::from(heartbeat.active_tasks))
        .bind(languages)
        .bind(runtime_versions)
        .bind(&heartbeat.sandbox_runtime)
        .bind(heartbeat.message_id)
        .execute(&self.database)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use project_balloon_contracts::{WORKER_HEARTBEAT_SCHEMA_VERSION, WorkerHeartbeat};
    use sqlx::PgPool;
    use time::{Duration, OffsetDateTime};
    use uuid::Uuid;

    use crate::features::judge_dispatch::heartbeat_processor::WorkerHeartbeatProcessor;

    #[sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
    async fn latest_heartbeat_wins_and_stale_delivery_cannot_regress_capacity(pool: PgPool) {
        let now = OffsetDateTime::now_utc();
        let mut heartbeat = WorkerHeartbeat {
            schema_version: WORKER_HEARTBEAT_SCHEMA_VERSION,
            message_id: Uuid::new_v4(),
            worker_id: "heartbeat-test-worker".to_owned(),
            instance_id: Uuid::new_v4(),
            started_at: now - Duration::MINUTE,
            occurred_at: now,
            capacity: 4,
            active_tasks: 2,
            languages: vec!["c".to_owned(), "cpp".to_owned()],
            runtime_versions: BTreeMap::from([("cpp".to_owned(), "12.2.0".to_owned())]),
            sandbox_runtime: Some("runsc".to_owned()),
        };
        let processor = WorkerHeartbeatProcessor::new(pool.clone());
        processor.apply(&heartbeat).await.expect("apply current heartbeat");

        heartbeat.message_id = Uuid::new_v4();
        heartbeat.occurred_at = now - Duration::SECOND;
        heartbeat.capacity = 1;
        heartbeat.active_tasks = 0;
        processor.apply(&heartbeat).await.expect("ignore stale heartbeat");

        let persisted = sqlx::query_as::<_, (i32, i32, OffsetDateTime)>(
            "SELECT capacity, active_tasks, last_seen_at FROM judge_workers WHERE worker_id = $1",
        )
        .bind(&heartbeat.worker_id)
        .fetch_one(&pool)
        .await
        .expect("load Worker heartbeat");
        assert_eq!((persisted.0, persisted.1), (4, 2));
        assert_eq!(persisted.2.unix_timestamp_nanos() / 1_000, now.unix_timestamp_nanos() / 1_000);
    }

    #[sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
    async fn a_heartbeat_above_smallint_range_is_stored(pool: PgPool) {
        // P3-059: the wire contract is u16 while the column used to be smallint,
        // so a large worker made every heartbeat fail. The column is integer now
        // and the write must no longer narrow through i16.
        let now = OffsetDateTime::now_utc();
        let heartbeat = WorkerHeartbeat {
            schema_version: WORKER_HEARTBEAT_SCHEMA_VERSION,
            message_id: Uuid::new_v4(),
            worker_id: "wide-heartbeat-worker".to_owned(),
            instance_id: Uuid::new_v4(),
            started_at: now - Duration::MINUTE,
            occurred_at: now,
            capacity: u16::MAX,
            active_tasks: 40_000,
            languages: vec!["c".to_owned()],
            runtime_versions: BTreeMap::new(),
            sandbox_runtime: None,
        };
        WorkerHeartbeatProcessor::new(pool.clone())
            .apply(&heartbeat)
            .await
            .expect("a u16 heartbeat fits the integer column");
        let stored = sqlx::query_as::<_, (i32, i32)>(
            "SELECT capacity, active_tasks FROM judge_workers WHERE worker_id = $1",
        )
        .bind(&heartbeat.worker_id)
        .fetch_one(&pool)
        .await
        .expect("load wide heartbeat");
        assert_eq!(stored, (i32::from(u16::MAX), 40_000));
    }
}
