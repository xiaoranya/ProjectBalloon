use std::{sync::Mutex, time::Duration};

use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use tracing::{error, warn};

use crate::error::AppError;
use crate::features::realtime::RealtimeOutbox;

// Keep an end timestamp typo recoverable during the normal administrative
// extension window. Explicit transitions remain the only way to reopen a
// contest after automatic finalization.
const AUTOMATIC_END_GRACE_SECONDS: i32 = 60;
/// Bounded retries for the durable scoreboard backfill after a contest ends.
const MAX_BACKFILL_ATTEMPTS: u32 = 5;
const BACKFILL_RETRY_BASE_SECONDS: u64 = 30;

/// A scoreboard backfill that has to be retried on a later tick.
struct PendingBackfill {
    contest_id: i64,
    attempts: u32,
    next_attempt: tokio::time::Instant,
}

pub struct ContestLifecycleRunner {
    database: PgPool,
    poll_interval: Duration,
    outbox: Option<RealtimeOutbox>,
    projection: Option<crate::features::scoreboard::ScoreboardProjection>,
    /// Backfills that failed once and need another try. Process-local on
    /// purpose: it only has to survive until the next tick, and a restart
    /// simply stops retrying (the cells stay unbuilt rather than wrong).
    pending_backfills: Mutex<Vec<PendingBackfill>>,
}

impl ContestLifecycleRunner {
    #[must_use]
    pub const fn new(database: PgPool) -> Self {
        Self {
            database,
            poll_interval: Duration::from_secs(1),
            outbox: None,
            projection: None,
            pending_backfills: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn with_outbox_option(mut self, outbox: Option<RealtimeOutbox>) -> Self {
        self.outbox = outbox;
        self
    }

    #[must_use]
    pub fn with_projection_option(
        mut self,
        projection: Option<crate::features::scoreboard::ScoreboardProjection>,
    ) -> Self {
        self.projection = projection;
        self
    }

    #[cfg(test)]
    fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut ticker = tokio::time::interval(self.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(error) = self.advance_due().await {
                        warn!(?error, "automatic contest lifecycle advance failed");
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { return; }
                }
            }
        }
    }

    pub async fn advance_due(&self) -> Result<u64, AppError> {
        let mut transaction = self
            .database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin automatic contest lifecycle", error))?;
        let mut changed = 0;
        let started = transition_due(
            &self.outbox,
            &mut transaction,
            "FROZEN_CONFIG",
            "RUNNING",
            "STARTED",
            "start_at",
            "CONTEST_AUTO_STARTED",
        )
        .await?;
        changed += started.len();
        let frozen = record_freezes(&self.outbox, &mut transaction).await?;
        changed += frozen.len();
        let mut ended = transition_due(
            &self.outbox,
            &mut transaction,
            "RUNNING",
            "ENDED",
            "ENDED",
            "end_at",
            "CONTEST_AUTO_ENDED",
        )
        .await?;
        changed += ended.len();
        ended.extend(
            transition_due(
                &self.outbox,
                &mut transaction,
                "PAUSED",
                "ENDED",
                "ENDED",
                "end_at",
                "CONTEST_AUTO_ENDED",
            )
            .await?,
        );
        transaction
            .commit()
            .await
            .map_err(|error| AppError::internal("commit automatic contest lifecycle", error))?;
        self.maintain_scoreboard_projection(&started, &frozen, &ended).await;
        Ok(changed as u64)
    }

    /// Contest lifecycle side effects for the Redis scoreboard projection:
    /// warm it on start, snapshot the frozen board at freeze, and backfill the
    /// durable DB projection once the contest ends (running contests no longer
    /// write `contest_scoreboard_cells` per judgement).
    async fn maintain_scoreboard_projection(&self, started: &[i64], frozen: &[i64], ended: &[i64]) {
        let Some(projection) = &self.projection else { return };
        for contest_id in started {
            if let Err(error) = projection.rebuild_contest(&self.database, *contest_id).await {
                warn!(?error, %contest_id, "scoreboard projection warm-up failed");
            }
        }
        for contest_id in frozen {
            if let Err(error) = projection.freeze_snapshot(&self.database, *contest_id).await {
                warn!(?error, %contest_id, "scoreboard freeze snapshot failed");
            }
        }
        for contest_id in ended {
            self.backfill_once(*contest_id).await;
        }
        self.retry_pending_backfills().await;
    }

    /// Backfills one contest and records a retry when it fails. A contest only
    /// ends once, so an attempt that failed here used to be the last one: the
    /// durable cells stayed unbuilt until somebody noticed.
    async fn backfill_once(&self, contest_id: i64) {
        match backfill_cells(&self.database, contest_id).await {
            Ok(()) => {
                let mut pending = self
                    .pending_backfills
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pending.retain(|entry| entry.contest_id != contest_id);
            }
            Err(error) => {
                let mut pending = self
                    .pending_backfills
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let attempts = match pending.iter_mut().find(|e| e.contest_id == contest_id) {
                    Some(entry) => {
                        entry.attempts = entry.attempts.saturating_add(1);
                        entry.attempts
                    }
                    None => {
                        pending.push(PendingBackfill {
                            contest_id,
                            attempts: 1,
                            next_attempt: tokio::time::Instant::now(),
                        });
                        1
                    }
                };
                if attempts >= MAX_BACKFILL_ATTEMPTS {
                    pending.retain(|entry| entry.contest_id != contest_id);
                    error!(
                        ?error,
                        %contest_id,
                        attempts,
                        "scoreboard DB backfill failed; giving up until the next restart"
                    );
                    return;
                }
                let delay = Duration::from_secs(
                    BACKFILL_RETRY_BASE_SECONDS.saturating_mul(1 << attempts.min(4)),
                );
                if let Some(entry) = pending.iter_mut().find(|e| e.contest_id == contest_id) {
                    entry.next_attempt = tokio::time::Instant::now() + delay;
                }
                warn!(
                    ?error,
                    %contest_id,
                    attempts,
                    "scoreboard DB backfill failed; retrying later"
                );
            }
        }
    }

    async fn retry_pending_backfills(&self) {
        let due: Vec<i64> = {
            let pending =
                self.pending_backfills.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = tokio::time::Instant::now();
            pending
                .iter()
                .filter(|entry| entry.next_attempt <= now)
                .map(|entry| entry.contest_id)
                .collect()
        };
        for contest_id in due {
            self.backfill_once(contest_id).await;
        }
    }
}

/// Recomputes the durable `contest_scoreboard_cells/rows` for a finished
/// contest from the authoritative submission history (one bounded rescan per
/// cell, once per contest).
/// Cells recomputed per transaction during the post-contest backfill.
///
/// Every rebuilt cell fires `trg_scoreboard_cell_revision`, which updates the
/// same `contests` row. One transaction for the whole contest therefore held
/// that row lock for the entire rebuild and produced one dead tuple per cell;
/// committing per batch releases the lock and lets the autovacuum catch up.
const BACKFILL_CELLS_PER_BATCH: usize = 200;

async fn backfill_cells(database: &PgPool, contest_id: i64) -> Result<(), AppError> {
    // `scoring_mode` cannot change once the contest ended, so read it once for
    // all cells instead of once per cell.
    let scoring_mode = {
        let mut transaction = database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin scoreboard backfill", error))?;
        let mode =
            sqlx::query_scalar::<_, String>("SELECT scoring_mode FROM contests WHERE id = $1")
                .bind(contest_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(|error| AppError::internal("load contest scoring mode", error))?;
        transaction
            .commit()
            .await
            .map_err(|error| AppError::internal("commit scoreboard backfill", error))?;
        mode
    };
    let pairs = sqlx::query_as::<_, (i64, i64)>(
        "SELECT DISTINCT team_id, problem_id FROM submissions WHERE contest_id = $1
         ORDER BY team_id, problem_id",
    )
    .bind(contest_id)
    .fetch_all(database)
    .await
    .map_err(|error| AppError::internal("load scoreboard backfill cells", error))?;
    for batch in pairs.chunks(BACKFILL_CELLS_PER_BATCH) {
        let mut transaction = database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin scoreboard backfill batch", error))?;
        for (team_id, problem_id) in batch {
            crate::features::scoreboard::rebuild_cell_with_mode(
                &mut transaction,
                contest_id,
                *team_id,
                *problem_id,
                &scoring_mode,
            )
            .await
            .map_err(|error| AppError::internal("backfill scoreboard cell", error))?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| AppError::internal("commit scoreboard backfill batch", error))?;
    }
    Ok(())
}

async fn transition_due(
    outbox: &Option<RealtimeOutbox>,
    transaction: &mut Transaction<'_, Postgres>,
    from: &'static str,
    to: &'static str,
    milestone: &'static str,
    timestamp_column: &'static str,
    audit_action: &'static str,
) -> Result<Vec<i64>, AppError> {
    let due_condition = if timestamp_column == "end_at" {
        format!("{timestamp_column} <= now() - interval '{AUTOMATIC_END_GRACE_SECONDS} seconds'")
    } else {
        format!("{timestamp_column} <= now()")
    };
    let sql = format!(
        "SELECT id,{timestamp_column} FROM contests WHERE status=$1 AND deleted_at IS NULL AND {timestamp_column} IS NOT NULL AND {due_condition} ORDER BY {timestamp_column},id FOR UPDATE SKIP LOCKED LIMIT 100"
    );
    // The pair is fixed at the call site, but the domain state machine stays
    // the single source of truth for what may follow what (P3-033).
    let parse_state = |value: &str| {
        use std::str::FromStr;
        crate::features::contests::ContestStatus::from_str(value)
            .map(crate::features::contests::ContestStatus::domain)
            .map_err(|_| {
                AppError::internal_message(
                    "schedule automatic lifecycle transition",
                    format!("unknown contest state {value}"),
                )
            })
    };
    let from_state = parse_state(from)?;
    let to_state = parse_state(to)?;
    if !from_state.can_transition_to(to_state) {
        return Err(AppError::internal_message(
            "schedule automatic lifecycle transition",
            format!("{from}->{to} is not a legal transition"),
        ));
    }
    let due = sqlx::query_as::<_, (i64, time::OffsetDateTime)>(sqlx::AssertSqlSafe(sql))
        .bind(from)
        .fetch_all(&mut **transaction)
        .await
        .map_err(|error| AppError::internal("load due contest lifecycle transitions", error))?;
    for (contest_id, scheduled_at) in &due {
        let changed = sqlx::query("UPDATE contests SET status=$2,version=version+1,updated_at=now() WHERE id=$1 AND status=$3").bind(contest_id).bind(to).bind(from).execute(&mut **transaction).await.map_err(|error| AppError::internal("advance contest lifecycle", error))?.rows_affected();
        if changed != 1 {
            // The row was locked above, so this should be unreachable — but
            // writing milestones and audit trails for a transition that did
            // not happen would be worse than skipping one (P3-033).
            warn!(
                contest_id = *contest_id,
                from, to, "automatic lifecycle transition matched no row; skipping"
            );
            continue;
        }
        insert_milestone(transaction, *contest_id, milestone, *scheduled_at, from, to).await?;
        automatic_audit(transaction, *contest_id, audit_action, &format!("{from}->{to}")).await?;
        lifecycle_event(
            outbox,
            *contest_id,
            audit_action,
            json!({"from":from,"to":to,"scheduledAt":scheduled_at}),
        )
        .await;
    }
    Ok(due.into_iter().map(|(contest_id, _)| contest_id).collect())
}

async fn record_freezes(
    outbox: &Option<RealtimeOutbox>,
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<Vec<i64>, AppError> {
    let due = sqlx::query_as::<_, (i64, time::OffsetDateTime, String)>(
        r#"
        SELECT c.id,c.freeze_at,c.status
        FROM contests c
        WHERE c.deleted_at IS NULL
            AND c.freeze_at IS NOT NULL
            AND c.freeze_at<=now()
            AND c.status IN('RUNNING','PAUSED','ENDED','ARCHIVED')
            AND NOT EXISTS(
                SELECT 1 FROM contest_lifecycle_milestones m
                WHERE m.contest_id=c.id AND m.milestone='FROZEN'
            )
        ORDER BY c.freeze_at,c.id
        FOR UPDATE OF c SKIP LOCKED
        LIMIT 100
        "#,
    )
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| AppError::internal("load due contest freezes", error))?;
    for (contest_id, scheduled_at, status) in &due {
        insert_milestone(transaction, *contest_id, "FROZEN", *scheduled_at, status, status).await?;
        automatic_audit(
            transaction,
            *contest_id,
            "CONTEST_AUTO_FROZEN",
            &format!("{status}->{status}"),
        )
        .await?;
        lifecycle_event(
            outbox,
            *contest_id,
            "CONTEST_AUTO_FROZEN",
            json!({"status":status,"scheduledAt":scheduled_at}),
        )
        .await;
    }
    Ok(due.into_iter().map(|(contest_id, _, _)| contest_id).collect())
}

async fn insert_milestone(
    transaction: &mut Transaction<'_, Postgres>,
    contest_id: i64,
    milestone: &str,
    scheduled_at: time::OffsetDateTime,
    from: &str,
    to: &str,
) -> Result<(), AppError> {
    sqlx::query("INSERT INTO contest_lifecycle_milestones(contest_id,milestone,scheduled_at,previous_status,new_status) VALUES($1,$2,$3,$4,$5) ON CONFLICT(contest_id,milestone) DO NOTHING").bind(contest_id).bind(milestone).bind(scheduled_at).bind(from).bind(to).execute(&mut **transaction).await.map(|_|()).map_err(|error|AppError::internal("record contest lifecycle milestone",error))
}
async fn automatic_audit(
    transaction: &mut Transaction<'_, Postgres>,
    contest_id: i64,
    action: &str,
    result: &str,
) -> Result<(), AppError> {
    sqlx::query("INSERT INTO audit_logs(actor_user_id,action,target_type,target_id,request_ip,result) VALUES(NULL,$1,'CONTEST',$2,'system',$3)").bind(action).bind(contest_id.to_string()).bind(result).execute(&mut **transaction).await.map(|_|()).map_err(|error|AppError::internal("audit automatic contest lifecycle",error))
}
async fn lifecycle_event(
    outbox: &Option<RealtimeOutbox>,
    contest_id: i64,
    event_type: &str,
    payload: serde_json::Value,
) {
    // Best-effort: `enqueue_optional` logs and swallows Redis failures, so a
    // blip can never abort this transition batch after its writes landed.
    crate::features::realtime::outbox::enqueue_optional(
        outbox.as_ref(),
        contest_id,
        event_type,
        "PUBLIC",
        None,
        payload,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::PgPool;

    #[sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires PostgreSQL"]
    async fn automatic_lifecycle_is_ordered_idempotent_and_multi_instance_safe(pool: PgPool) {
        let contest = sqlx::query_scalar::<_,i64>("INSERT INTO contests(name,status,visibility,start_at,freeze_at,end_at) VALUES('Automatic Lifecycle','FROZEN_CONFIG','PUBLIC',now()-interval '3 hours',now()-interval '2 hours',now()-interval '1 hour') RETURNING id").fetch_one(&pool).await.expect("contest");
        let first =
            ContestLifecycleRunner::new(pool.clone()).with_poll_interval(Duration::from_millis(1));
        let second =
            ContestLifecycleRunner::new(pool.clone()).with_poll_interval(Duration::from_millis(1));
        let (a, b) = tokio::join!(first.advance_due(), second.advance_due());
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM contests WHERE id=$1")
                .bind(contest)
                .fetch_one(&pool)
                .await
                .expect("status"),
            "ENDED"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM contest_lifecycle_milestones WHERE contest_id=$1"
            )
            .bind(contest)
            .fetch_one(&pool)
            .await
            .expect("milestones"),
            3
        );
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM audit_logs WHERE target_id=$1 AND action LIKE 'CONTEST_AUTO_%'").bind(contest.to_string()).fetch_one(&pool).await.expect("audits"),3);
        assert_eq!(
            ContestLifecycleRunner::new(pool.clone()).advance_due().await.expect("repeat"),
            0
        );
    }
}
