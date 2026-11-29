use std::net::IpAddr;

use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;

use crate::{error::AppError, features::auth::model::AuthUser};

use crate::features::balloons::model::{
    BalloonStatsResponse, BalloonTaskResponse, DispatchPolicyRequest, DispatchPolicyResponse,
    DispatchQuery, NoteRequest,
};

pub struct BalloonService {
    database: PgPool,
    outbox: Option<crate::features::realtime::RealtimeOutbox>,
}

impl BalloonService {
    #[must_use]
    pub const fn new(database: PgPool) -> Self {
        Self { database, outbox: None }
    }

    #[must_use]
    pub fn with_outbox_option(
        mut self,
        outbox: Option<crate::features::realtime::RealtimeOutbox>,
    ) -> Self {
        self.outbox = outbox;
        self
    }

    pub(super) async fn list(
        &self,
        contest_id: i64,
        status: Option<String>,
        actor: &AuthUser,
    ) -> Result<Vec<BalloonTaskResponse>, AppError> {
        require_operator(actor)?;
        ensure_contest(&self.database, contest_id).await?;
        sqlx::query_as::<_, BalloonTaskResponse>(safe_sql!(
            "{BALLOON_TASK_SQL} WHERE task.contest_id = $1 AND ($2::text IS NULL OR task.status = $2) ORDER BY task.is_first_blood DESC, task.created_at, task.id LIMIT 2000"
        ))
        .bind(contest_id)
        .bind(status)
        .fetch_all(&self.database)
        .await
        .map_err(|error| AppError::internal("list balloon tasks", error))
    }

    pub(super) async fn stats(
        &self,
        contest_id: i64,
        actor: &AuthUser,
    ) -> Result<BalloonStatsResponse, AppError> {
        require_operator(actor)?;
        ensure_contest(&self.database, contest_id).await?;
        sqlx::query_as(
            r#"
            SELECT count(*) AS total,
                count(*) FILTER (WHERE status = 'PENDING') AS pending,
                count(*) FILTER (WHERE status = 'CLAIMED') AS claimed,
                count(*) FILTER (WHERE status = 'DELIVERED') AS delivered,
                count(*) FILTER (WHERE status = 'CANCELLED') AS cancelled,
                count(*) FILTER (WHERE is_first_blood) AS first_blood
            FROM balloon_tasks WHERE contest_id = $1
            "#,
        )
        .bind(contest_id)
        .fetch_one(&self.database)
        .await
        .map_err(|error| AppError::internal("load balloon statistics", error))
    }

    pub(super) async fn transition(
        &self,
        id: i64,
        action: &'static str,
        expected_version: i32,
        reason: Option<String>,
        actor: &AuthUser,
        ip: IpAddr,
    ) -> Result<BalloonTaskResponse, AppError> {
        require_operator(actor)?;
        if expected_version < 0 {
            return Err(AppError::validation("expectedVersion", "must not be negative"));
        }
        let mut tx = self
            .database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin balloon transition", error))?;
        let (contest_id, status, version) = sqlx::query_as::<_, (i64, String, i32)>(
            "SELECT task.contest_id, task.status, task.version FROM balloon_tasks task JOIN contests contest ON contest.id = task.contest_id AND contest.deleted_at IS NULL WHERE task.id = $1 FOR UPDATE OF task",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| AppError::internal("lock balloon task", error))?
        .ok_or_else(task_not_found)?;
        if version != expected_version {
            return Err(AppError::conflict(
                "BALLOON_VERSION_STALE",
                "Balloon task changed; reload and retry",
            ));
        }
        match action {
            "CLAIM" if status == "PENDING" => {
                sqlx::query("UPDATE balloon_tasks SET status = 'CLAIMED', claimed_by = $2, claimed_at = now(), updated_at = now(), version = version + 1 WHERE id = $1")
                    .bind(id).bind(actor.id).execute(&mut *tx).await
                    .map_err(|error| AppError::internal("claim balloon task", error))?;
            }
            // Any operator may deliver a claimed task. Delivery is terminal and
            // guarded by the optimistic version check, so a different operator
            // can finish a batch the claiming operator left behind. The task is
            // re-assigned to whoever actually delivered it for accurate records.
            "DELIVER" if status == "CLAIMED" => {
                sqlx::query("UPDATE balloon_tasks SET status = 'DELIVERED', claimed_by = $2, delivered_at = now(), updated_at = now(), version = version + 1 WHERE id = $1")
                    .bind(id).bind(actor.id).execute(&mut *tx).await
                    .map_err(|error| AppError::internal("deliver balloon task", error))?;
            }
            "CANCEL" if matches!(status.as_str(), "PENDING" | "CLAIMED") => {
                let reason = validate_reason(reason)?;
                sqlx::query("UPDATE balloon_tasks SET status = 'CANCELLED', delivered_at = NULL, cancelled_at = now(), cancelled_reason = $2, updated_at = now(), version = version + 1 WHERE id = $1")
                    .bind(id).bind(reason).execute(&mut *tx).await
                    .map_err(|error| AppError::internal("cancel balloon task", error))?;
            }
            "REOPEN" if status == "CANCELLED" => {
                sqlx::query(
                    r#"
                    UPDATE balloon_tasks
                    SET status = 'PENDING',
                        claimed_by = NULL,
                        claimed_at = NULL,
                        delivered_at = NULL,
                        cancelled_at = NULL,
                        cancelled_reason = NULL,
                        dispatch_attempts = 0,
                        last_dispatched_at = NULL,
                        reopened_count = reopened_count + 1,
                        updated_at = now(),
                        version = version + 1
                    WHERE id = $1
                    "#,
                )
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|error| AppError::internal("reopen balloon task", error))?;
            }
            _ => {
                return Err(AppError::conflict(
                    "BALLOON_STATE_CHANGED",
                    "Balloon task cannot perform this transition",
                ));
            }
        }
        audit_tx(&mut tx, actor.id, action, id, ip).await?;
        tx.commit()
            .await
            .map_err(|error| AppError::internal("commit balloon transition", error))?;
        // Refresh hint only: enqueue after the commit (S1).
        event_tx(self.outbox.as_ref(), contest_id, id, action).await;
        load(&self.database, id).await
    }

    pub(super) async fn note(
        &self,
        id: i64,
        request: NoteRequest,
        actor: &AuthUser,
        ip: IpAddr,
    ) -> Result<BalloonTaskResponse, AppError> {
        require_operator(actor)?;
        if request.expected_version < 0 {
            return Err(AppError::validation("expectedVersion", "must not be negative"));
        }
        let note = validate_note(request.note)?;
        let mut tx = self
            .database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin balloon note update", error))?;
        let contest_id = sqlx::query_scalar::<_, i64>(
            r#"
            UPDATE balloon_tasks task
            SET note = $2, updated_at = now(), version = version + 1
            WHERE task.id = $1 AND task.version = $3
                AND EXISTS (
                    SELECT 1 FROM contests contest
                    WHERE contest.id = task.contest_id AND contest.deleted_at IS NULL
                )
            RETURNING task.contest_id
            "#,
        )
        .bind(id)
        .bind(note)
        .bind(request.expected_version)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| AppError::internal("update balloon note", error))?
        .ok_or_else(|| {
            AppError::conflict(
                "BALLOON_VERSION_STALE",
                "Balloon task changed or no longer exists; reload and retry",
            )
        })?;
        audit_tx(&mut tx, actor.id, "NOTE", id, ip).await?;
        tx.commit().await.map_err(|error| AppError::internal("commit balloon note", error))?;
        // Refresh hint only: enqueue after the commit (S1).
        event_tx(self.outbox.as_ref(), contest_id, id, "NOTE").await;
        load(&self.database, id).await
    }

    pub(super) async fn dispatch_policy(
        &self,
        contest_id: i64,
        actor: &AuthUser,
    ) -> Result<DispatchPolicyResponse, AppError> {
        require_operator(actor)?;
        ensure_contest(&self.database, contest_id).await?;
        Ok(sqlx::query_as::<_, DispatchPolicyResponse>("SELECT contest_id,strategy,max_batch,cooldown_seconds,zone_order::jsonb AS zone_order,updated_at FROM balloon_dispatch_policies WHERE contest_id=$1")
            .bind(contest_id).fetch_optional(&self.database).await.map_err(|e|AppError::internal("load balloon dispatch policy",e))?
            .unwrap_or(DispatchPolicyResponse { contest_id, strategy: "PRIORITY".into(), max_batch: 10, cooldown_seconds: 0, zone_order: json!([]), updated_at: OffsetDateTime::now_utc() }))
    }

    pub(super) async fn update_dispatch_policy(
        &self,
        contest_id: i64,
        request: DispatchPolicyRequest,
        actor: &AuthUser,
    ) -> Result<DispatchPolicyResponse, AppError> {
        if !actor.is_super_admin()
            && !actor.has_permission(crate::features::auth::permissions::CONTEST_MANAGE)
        {
            return Err(AppError::forbidden(
                "BALLOON_POLICY_ADMIN_REQUIRED",
                "Contest manager access is required",
            ));
        }
        if !matches!(request.strategy.as_str(), "FIFO" | "PRIORITY" | "ZONE")
            || !(1..=100).contains(&request.max_batch)
            || !(0..=3600).contains(&request.cooldown_seconds)
            || request.zone_order.len() > 100
            || request.zone_order.iter().any(|v| v.trim().is_empty() || v.len() > 64)
        {
            return Err(AppError::validation(
                "dispatchPolicy",
                "strategy, limits, or zones are invalid",
            ));
        }
        ensure_contest(&self.database, contest_id).await?;
        if !actor.is_super_admin() {
            let assigned = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM contest_management_assignments WHERE contest_id = $1 AND user_id = $2)",
            )
            .bind(contest_id)
            .bind(actor.id)
            .fetch_one(&self.database)
            .await
            .map_err(|error| AppError::internal("check balloon policy scope", error))?;
            if !assigned {
                return Err(AppError::not_found("BALLOON_TASK_NOT_FOUND", "Contest was not found"));
            }
        }
        let zones = serde_json::to_string(&request.zone_order)
            .map_err(|e| AppError::internal("encode balloon zones", e))?;
        sqlx::query(
            r#"
            INSERT INTO balloon_dispatch_policies
                (contest_id,strategy,max_batch,cooldown_seconds,zone_order,updated_by_user_id)
            VALUES($1,$2,$3,$4,$5,$6)
            ON CONFLICT(contest_id) DO UPDATE
                SET strategy=EXCLUDED.strategy,
                    max_batch=EXCLUDED.max_batch,
                    cooldown_seconds=EXCLUDED.cooldown_seconds,
                    zone_order=EXCLUDED.zone_order,
                    updated_by_user_id=EXCLUDED.updated_by_user_id,
                    updated_at=now()
            "#,
        )
        .bind(contest_id)
        .bind(request.strategy)
        .bind(request.max_batch)
        .bind(request.cooldown_seconds)
        .bind(zones)
        .bind(actor.id)
        .execute(&self.database)
        .await
        .map_err(|e| AppError::internal("save balloon dispatch policy", e))?;
        self.dispatch_policy(contest_id, actor).await
    }

    pub(super) async fn dispatch(
        &self,
        contest_id: i64,
        query: DispatchQuery,
        actor: &AuthUser,
        request_ip: IpAddr,
    ) -> Result<Vec<BalloonTaskResponse>, AppError> {
        require_operator(actor)?;
        let policy = self.dispatch_policy(contest_id, actor).await?;
        let limit = query.limit.unwrap_or(policy.max_batch);
        if limit < 1 || limit > policy.max_batch {
            return Err(AppError::validation("limit", "must be within the configured batch limit"));
        }
        let zone = query.zone.as_deref().map(str::trim).filter(|v| !v.is_empty());
        if zone.is_some_and(|value| value.len() > 64) {
            return Err(AppError::validation("zone", "must not exceed 64 characters"));
        }
        let zones: Vec<String> =
            serde_json::from_value(policy.zone_order.clone()).unwrap_or_default();
        let sql = format!(
            r#"
            WITH candidates AS (
                SELECT id FROM balloon_tasks
                WHERE contest_id=$1 AND status='PENDING'
                    AND ($2::text IS NULL OR delivery_zone=$2)
                    AND (last_dispatched_at IS NULL
                        OR last_dispatched_at<=now()-make_interval(secs=>$3))
                ORDER BY CASE WHEN $4='ZONE'
                        THEN coalesce(array_position($5::text[],delivery_zone),2147483647)
                        ELSE 0 END,
                    CASE WHEN $4='PRIORITY' THEN priority ELSE 0 END DESC,
                    is_first_blood DESC, created_at,id
                LIMIT $6
                FOR UPDATE SKIP LOCKED
            ),
            claimed AS (
                UPDATE balloon_tasks
                SET status='CLAIMED',claimed_by=$7,claimed_at=now(),last_dispatched_at=now(),
                    dispatch_attempts=dispatch_attempts+1,updated_at=now(),version=version+1
                WHERE id IN(SELECT id FROM candidates)
                RETURNING id
            )
            {BALLOON_TASK_SQL}
            JOIN claimed ON claimed.id=task.id
            ORDER BY task.priority DESC,task.created_at,task.id
            "#
        );
        let mut transaction = self
            .database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin balloon dispatch", error))?;
        let dispatched = sqlx::query_as::<_, BalloonTaskResponse>(sqlx::AssertSqlSafe(sql))
            .bind(contest_id)
            .bind(zone)
            .bind(policy.cooldown_seconds)
            .bind(policy.strategy)
            .bind(zones)
            .bind(limit)
            .bind(actor.id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(|e| AppError::internal("dispatch balloon tasks", e))?;
        // A dispatch hands tasks to runners; without an audit row nobody can tell
        // who released a batch, or when.
        for task in &dispatched {
            sqlx::query(
                "INSERT INTO audit_logs (actor_user_id, action, target_type, target_id, request_ip, result) VALUES ($1, 'BALLOON_TASK_DISPATCHED', 'BALLOON_TASK', $2, $3, 'success')",
            )
            .bind(actor.id)
            .bind(task.id)
            .bind(request_ip.to_string())
            .execute(&mut *transaction)
            .await
            .map_err(|error| AppError::internal("audit balloon dispatch", error))?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| AppError::internal("commit balloon dispatch", error))?;
        Ok(dispatched)
    }
}

const BALLOON_TASK_SQL: &str = r#"SELECT task.id, task.contest_id, task.team_id, task.problem_id,
 task.submission_id, task.color, task.is_first_blood, task.status, task.seat_no,
 coalesce(task.team_name, '') AS team_name, coalesce(task.problem_alias, '') AS problem_alias,
 task.note, task.claimed_by AS claimed_by_user_id, task.claimed_at, task.delivered_at,
 task.cancelled_at, task.cancelled_reason, task.created_at, task.updated_at,
 task.version, task.reopened_count, task.priority, task.delivery_zone, task.dispatch_attempts,
 task.last_dispatched_at FROM balloon_tasks task"#;

pub(crate) async fn generate_for_accepted(
    outbox: Option<&crate::features::realtime::RealtimeOutbox>,
    tx: &mut Transaction<'_, Postgres>,
    submission_id: i64,
    contest_id: i64,
    team_id: i64,
    problem_id: i64,
    accepted: bool,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("balloon:{contest_id}:{problem_id}"))
        .execute(&mut **tx)
        .await?;
    let task_id = if !accepted {
        // A rejudge that revokes the acceptance must also retract the balloon
        // the first judgement produced (P3-035): pending or in-flight tasks are
        // cancelled; an already-delivered balloon stays a manual matter.
        sqlx::query(
            r#"
            UPDATE balloon_tasks task
            SET status = 'CANCELLED', delivered_at = NULL, cancelled_at = now(),
                cancelled_reason = 'VERDICT_REVOKED', updated_at = now(),
                version = version + 1
            WHERE task.submission_id = $1 AND task.contest_id = $2
                AND task.status IN ('PENDING', 'CLAIMED')
            RETURNING id
            "#,
        )
        .bind(submission_id)
        .bind(contest_id)
        .fetch_optional(&mut **tx)
        .await?;
        None
    } else {
        sqlx::query_scalar::<_, i64>(
            r#"
        INSERT INTO balloon_tasks
            (contest_id, team_id, problem_id, submission_id, color, status,
             seat_no, team_name, problem_alias)
        SELECT submission.contest_id, submission.team_id, submission.problem_id, submission.id,
               problem.color, 'PENDING', team.seat_no, team.name, problem.alias
        FROM submissions submission
        JOIN contests contest ON contest.id = submission.contest_id
            AND contest.deleted_at IS NULL
            -- ENDED is included so the post-contest judging drain still
            -- produces the balloons for accepted submissions.
            AND contest.status IN ('RUNNING', 'PAUSED', 'ENDED')
            -- Freeze is judged by the submission time, never by when the
            -- judgement finished: a backlog drained after the freeze must not
            -- lose the balloons of submissions accepted before it.
            AND contest.freeze_at IS NOT NULL
            AND submission.submitted_at < contest.freeze_at
        JOIN contest_teams roster ON roster.contest_id = submission.contest_id
            AND roster.team_id = submission.team_id
            AND roster.participation_type IN ('OFFICIAL', 'STAR')
        JOIN contest_problems problem ON problem.contest_id = submission.contest_id
            AND problem.problem_id = submission.problem_id
            AND problem.color IS NOT NULL AND btrim(problem.color) <> ''
        JOIN teams team ON team.id = submission.team_id
        WHERE submission.id = $1 AND submission.contest_id = $2
            AND submission.team_id = $3 AND submission.problem_id = $4
        ON CONFLICT (contest_id, team_id, problem_id) DO UPDATE
            -- A verdict-revoked row must not block the team's genuinely
            -- re-solved problem: revive it. Operator-cancelled tasks keep
            -- their decision and still suppress duplicates. Every column is
            -- table-qualified: the SELECT joins relations (contests,
            -- submissions, ...) that carry columns of the same names, and
            -- unqualified references would be ambiguous.
            SET status = 'PENDING', cancelled_at = NULL, cancelled_reason = NULL,
                submission_id = EXCLUDED.submission_id, color = EXCLUDED.color,
                seat_no = EXCLUDED.seat_no, team_name = EXCLUDED.team_name,
                problem_alias = EXCLUDED.problem_alias, delivered_at = NULL,
                claimed_at = NULL, claimed_by = NULL, updated_at = now(),
                version = balloon_tasks.version + 1
            WHERE balloon_tasks.status = 'CANCELLED'
                AND balloon_tasks.cancelled_reason = 'VERDICT_REVOKED'
        RETURNING id
        "#,
        )
        .bind(submission_id)
        .bind(contest_id)
        .bind(team_id)
        .bind(problem_id)
        .fetch_optional(&mut **tx)
        .await?
    };
    sqlx::query("UPDATE balloon_tasks SET is_first_blood = false WHERE contest_id = $1 AND problem_id = $2 AND is_first_blood")
        .bind(contest_id).bind(problem_id).execute(&mut **tx).await?;
    sqlx::query(
        r#"
        UPDATE balloon_tasks task SET is_first_blood = true
        WHERE task.id = (
            SELECT candidate.id FROM balloon_tasks candidate
            JOIN submissions submission ON submission.id = candidate.submission_id
            -- First blood is an official-ranking fact: STAR teams get their
            -- balloon but never take the honour away from an official team.
            JOIN contest_teams roster ON roster.contest_id = candidate.contest_id
                AND roster.team_id = candidate.team_id
                AND roster.participation_type = 'OFFICIAL'
            WHERE candidate.contest_id = $1 AND candidate.problem_id = $2
              -- Eligibility follows the underlying submission, not the task's
              -- delivery state: cancelling a balloon must not drift the honour
              -- to a later team (P3-034), while a rejudged-away acceptance
              -- genuinely gives it up (P3-035).
              AND submission.verdict = 'ACCEPTED'
            ORDER BY submission.submitted_at, candidate.team_id, candidate.submission_id
            LIMIT 1
        )
        "#,
    )
    .bind(contest_id)
    .bind(problem_id)
    .execute(&mut **tx)
    .await?;
    if let Some(task_id) = task_id {
        // Best-effort refresh hint, same semantics as every other enqueue site:
        // failures are logged inside `enqueue_optional`.
        crate::features::realtime::outbox::enqueue_optional(
            outbox,
            contest_id,
            "BALLOON_TASK_CREATED",
            "STAFF",
            None,
            json!({"balloonTaskId": task_id, "teamId": team_id, "problemId": problem_id}),
        )
        .await;
    }
    Ok(task_id)
}

async fn load(database: &PgPool, id: i64) -> Result<BalloonTaskResponse, AppError> {
    sqlx::query_as::<_, BalloonTaskResponse>(safe_sql!("{BALLOON_TASK_SQL} WHERE task.id = $1"))
        .bind(id)
        .fetch_optional(database)
        .await
        .map_err(|error| AppError::internal("load balloon task", error))?
        .ok_or_else(task_not_found)
}

async fn ensure_contest(database: &PgPool, contest_id: i64) -> Result<(), AppError> {
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM contests WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(contest_id)
    .fetch_one(database)
    .await
    .map_err(|error| AppError::internal("check balloon contest", error))?;
    if exists { Ok(()) } else { Err(task_not_found()) }
}

fn require_operator(actor: &AuthUser) -> Result<(), AppError> {
    if actor.is_super_admin()
        || actor.has_permission(crate::features::auth::permissions::BALLOON_MANAGE)
    {
        Ok(())
    } else {
        Err(AppError::forbidden(
            "BALLOON_PERMISSION_REQUIRED",
            "Balloon management permission is required",
        ))
    }
}

pub(super) fn validate_status(status: Option<String>) -> Result<Option<String>, AppError> {
    status
        .map(|status| {
            let status = status.trim().to_ascii_uppercase();
            if matches!(status.as_str(), "PENDING" | "CLAIMED" | "DELIVERED" | "CANCELLED") {
                Ok(status)
            } else {
                Err(AppError::validation("status", "contains an unsupported balloon status"))
            }
        })
        .transpose()
}

pub(super) fn validate_reason(reason: Option<String>) -> Result<String, AppError> {
    let reason = reason.unwrap_or_default().replace(['\r', '\n'], " ").trim().to_owned();
    if reason.is_empty() || reason.chars().count() > 255 {
        Err(AppError::validation("reason", "must contain 1 to 255 characters"))
    } else {
        Ok(reason)
    }
}

pub(super) fn validate_note(note: Option<String>) -> Result<Option<String>, AppError> {
    note.map(|note| {
        let note = note.replace('\r', "").trim().to_owned();
        if note.chars().count() > 2000 {
            Err(AppError::validation("note", "must contain at most 2000 characters"))
        } else if note.is_empty() {
            Ok(None)
        } else {
            Ok(Some(note))
        }
    })
    .transpose()
    .map(Option::flatten)
}

async fn audit_tx(
    tx: &mut Transaction<'_, Postgres>,
    actor: i64,
    action: &str,
    id: i64,
    ip: IpAddr,
) -> Result<(), AppError> {
    sqlx::query("INSERT INTO audit_logs (actor_user_id, action, target_type, target_id, request_ip, result) VALUES ($1, $2, 'BALLOON_TASK', $3, $4, 'success')")
        .bind(actor).bind(format!("BALLOON_{action}" )).bind(id.to_string()).bind(ip.to_string())
        .execute(&mut **tx).await.map(|_| ())
        .map_err(|error| AppError::internal("record balloon audit", error))
}

async fn event_tx(
    outbox: Option<&crate::features::realtime::RealtimeOutbox>,
    contest_id: i64,
    id: i64,
    action: &str,
) {
    // Best-effort refresh hint: failures are logged inside `enqueue_optional`.
    crate::features::realtime::outbox::enqueue_optional(
        outbox,
        contest_id,
        "BALLOON_TASK_UPDATED",
        "STAFF",
        None,
        json!({"balloonTaskId": id, "action": action}),
    )
    .await
}

fn task_not_found() -> AppError {
    AppError::not_found("BALLOON_TASK_NOT_FOUND", "Balloon task was not found")
}

#[cfg(test)]
mod tests {
    use super::require_operator;
    use crate::features::auth::model::{UserType, user_for_test};
    use crate::features::auth::permissions;

    #[test]
    fn balloon_gate_accepts_super_admins_and_balloon_managers() {
        assert!(require_operator(&user_for_test(UserType::SuperAdmin, &[])).is_ok());
        assert!(
            require_operator(&user_for_test(UserType::Staff, &[permissions::BALLOON_MANAGE]))
                .is_ok()
        );
    }

    #[test]
    fn balloon_gate_rejects_operators_without_the_permission() {
        let error = require_operator(&user_for_test(UserType::Staff, &[]))
            .expect_err("missing permission must be rejected");
        assert_eq!(error.code(), "BALLOON_PERMISSION_REQUIRED");
    }
}
