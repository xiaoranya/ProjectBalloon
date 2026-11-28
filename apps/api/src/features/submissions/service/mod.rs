use std::net::IpAddr;

use project_balloon_contracts::{JUDGE_TASK_SCHEMA_VERSION, JudgeMode, JudgeTask};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    error::AppError,
    features::{
        auth::model::{AuthUser, UserType},
        scoreboard,
    },
    object_storage::{ObjectStorageHandle, keys},
    object_storage_cleanup::defer_failed_cleanup,
};

use crate::features::submissions::model::{
    RejudgeRequest, RejudgeResponse, SubmitResponse, ValidatedSubmission, source_fingerprint,
    source_similarity_signature,
};

const SUBMISSION_LIMIT_PER_MINUTE: i64 = 20;

#[derive(sqlx::FromRow)]
struct SubmissionContext {
    team_id: i64,
    time_limit_ms: i32,
    memory_limit_mb: i32,
    output_limit_kb: i32,
    languages: String,
    testdata_version: i32,
    testdata_object_key: String,
    testdata_sha256: String,
    judge_mode: String,
    interactor_object_key: Option<String>,
    interactor_sha256: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RejudgeContext {
    contest_status: String,
    team_id: i64,
    problem_id: i64,
    language: String,
    source_object_key: String,
    source_sha256: Option<String>,
    time_limit_ms: i32,
    memory_limit_mb: i32,
    output_limit_kb: i32,
    languages: String,
    testdata_version: i32,
    testdata_object_key: String,
    testdata_sha256: String,
    judge_mode: String,
    interactor_object_key: Option<String>,
    interactor_sha256: Option<String>,
    active_judgement_id: Uuid,
    active_completed_at: Option<OffsetDateTime>,
}

pub struct SubmissionService {
    pub(super) database: PgPool,
    pub(super) outbox: Option<crate::features::realtime::RealtimeOutbox>,
    pub(super) projection: Option<crate::features::scoreboard::ScoreboardProjection>,
}

impl SubmissionService {
    #[must_use]
    pub const fn new(database: PgPool) -> Self {
        Self { database, outbox: None, projection: None }
    }

    #[must_use]
    pub fn with_projection_option(
        mut self,
        projection: Option<crate::features::scoreboard::ScoreboardProjection>,
    ) -> Self {
        self.projection = projection;
        self
    }

    #[must_use]
    pub fn with_outbox_option(
        mut self,
        outbox: Option<crate::features::realtime::RealtimeOutbox>,
    ) -> Self {
        self.outbox = outbox;
        self
    }

    pub async fn submit(
        &self,
        contest_id: i64,
        command: ValidatedSubmission,
        idempotency_key: Option<&str>,
        actor: &AuthUser,
        request_ip: IpAddr,
        storage: &ObjectStorageHandle,
    ) -> Result<SubmitResponse, AppError> {
        if contest_id <= 0 {
            return Err(AppError::validation("contestId", "must be positive"));
        }
        if actor.user_type != UserType::Team {
            return Err(AppError::forbidden(
                "TEAM_ACCOUNT_REQUIRED",
                "Only a team account can create submissions",
            ));
        }
        // An explicitly empty header is a client bug; absent means "legacy
        // client, no deduplication".
        let idempotency_key =
            idempotency_key.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
        if idempotency_key.as_deref().is_some_and(|key| key.len() > MAX_IDEMPOTENCY_KEY_LEN) {
            return Err(AppError::validation("Idempotency-Key", "must be at most 128 characters"));
        }
        let preflight =
            load_context_pool(&self.database, contest_id, command.problem_id, actor.id).await?;
        require_language(&preflight.languages, &command.language)?;

        let source_sha256 = hex::encode(Sha256::digest(&command.source));
        let source_fingerprint = source_fingerprint(&command.source);
        let similarity = source_similarity_signature(&command.source);
        let source_object_key =
            keys::submission_source(contest_id, preflight.team_id, command.extension);
        // A replayed key means the source object is already stored under a
        // different generated key, so the upload below would be a stray object
        // the cleanup scanner eventually deletes anyway. Detect the replay
        // before writing anything: cheap, and no compensation path needed.
        if let Some(key) = idempotency_key.as_deref() {
            let fingerprint = IdempotentFingerprint {
                problem_id: command.problem_id,
                language: command.language.clone(),
                source_sha256: source_sha256.clone(),
            };
            if let Some(existing) =
                load_idempotent_replay(&self.database, preflight.team_id, key, &fingerprint).await?
            {
                return Ok(existing);
            }
        }
        // OUTPUT_ONLY submissions carry a ZIP; the practice side already
        // stores it under the zip media type (P3-009).
        let source_content_type = if command.language.eq_ignore_ascii_case("output") {
            "application/zip"
        } else {
            "text/plain; charset=utf-8"
        };
        storage
            .backend()
            .put(
                storage.source_bucket(),
                &source_object_key,
                Some(source_content_type),
                command.source.clone(),
            )
            .await
            .map_err(|error| {
                AppError::internal("upload submission source", error)
                    .with_contest_id(contest_id)
                    .with_user_id(actor.id)
            })?;

        let persisted = self
            .persist(
                contest_id,
                command.problem_id,
                &command.language,
                i32::try_from(command.source.len()).map_err(|error| {
                    AppError::internal("convert source size", error)
                        .with_contest_id(contest_id)
                        .with_user_id(actor.id)
                })?,
                &source_object_key,
                &source_sha256,
                &source_fingerprint,
                similarity.simhash,
                similarity.token_count,
                idempotency_key.as_deref(),
                actor,
                request_ip,
            )
            .await;
        // Only a rolled-back transaction proves the object is unreferenced. A
        // failed COMMIT may still have persisted the row.
        if matches!(persisted, Err(PersistFailure::RolledBack(_)))
            && let Err(cleanup_error) =
                storage.backend().delete(storage.source_bucket(), &source_object_key).await
        {
            defer_failed_cleanup(
                &self.database,
                storage.source_bucket(),
                &source_object_key,
                "SUBMISSION_SOURCE_UPLOAD_COMPENSATION",
                cleanup_error.to_string(),
            )
            .await;
        }
        persisted.map_err(PersistFailure::into_app_error)
    }
}

/// Longest accepted `Idempotency-Key` header, matching the column width.
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// The submitted content an idempotency key must match to replay.
#[derive(Debug, Clone)]
struct IdempotentFingerprint {
    problem_id: i64,
    language: String,
    source_sha256: String,
}

/// Replays an earlier submission recorded under the same idempotency key.
///
/// The same key with identical content returns the original response, so a
/// client retrying after a timeout cannot create a second submission (and a
/// second penalty). The same key with different content is a client bug and is
/// rejected instead of silently judged. `None` means the key is unused.
async fn load_idempotent_replay(
    database: &PgPool,
    team_id: i64,
    key: &str,
    fingerprint: &IdempotentFingerprint,
) -> Result<Option<SubmitResponse>, AppError> {
    let existing = sqlx::query_as::<_, (i64, OffsetDateTime, i64, String, String)>(
        r#"
        SELECT id, submitted_at, problem_id, language, source_sha256
        FROM submissions
        WHERE team_id = $1 AND client_request_key = $2
        "#,
    )
    .bind(team_id)
    .bind(key)
    .fetch_optional(database)
    .await
    .map_err(|error| AppError::internal("look up idempotent submission", error))?;
    let Some((submission_id, submitted_at, existing_problem, existing_language, existing_sha)) =
        existing
    else {
        return Ok(None);
    };
    if existing_problem != fingerprint.problem_id
        || existing_language != fingerprint.language
        || existing_sha != fingerprint.source_sha256
    {
        return Err(AppError::conflict(
            "IDEMPOTENCY_KEY_REUSED",
            "This idempotency key was already used for a different submission",
        ));
    }
    let judgement_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM judgements WHERE submission_id = $1 AND active_marker IS TRUE",
    )
    .bind(submission_id)
    .fetch_one(database)
    .await
    .map_err(|error| AppError::internal("look up idempotent judgement", error))?;
    let status = sqlx::query_scalar::<_, String>("SELECT status FROM submissions WHERE id = $1")
        .bind(submission_id)
        .fetch_one(database)
        .await
        .map_err(|error| AppError::internal("look up idempotent status", error))?;
    let status = project_balloon_domain::SubmissionStatus::parse(&status)
        .map(project_balloon_domain::SubmissionStatus::as_str)
        .unwrap_or("PENDING");
    Ok(Some(SubmitResponse { submission_id, judgement_id, status, submitted_at }))
}

/// Why a submission insert failed, split by whether the uploaded source object
/// is safe to delete.
///
/// `COMMIT` returning an error does not mean the row was not written: the
/// server may have committed and the connection dropped before the reply.
/// Deleting the object then removes the source of a live submission, so that
/// case is kept separate and left to the orphan sweep (which waits out a grace
/// period and re-checks references).
pub(crate) enum PersistFailure {
    /// The transaction never reached `COMMIT`; nothing references the object.
    RolledBack(AppError),
    /// `COMMIT` was issued and its outcome is unknown; the row may exist.
    Uncertain(AppError),
}

impl From<AppError> for PersistFailure {
    fn from(error: AppError) -> Self {
        Self::RolledBack(error)
    }
}

impl PersistFailure {
    pub(crate) fn into_app_error(self) -> AppError {
        match self {
            Self::RolledBack(error) | Self::Uncertain(error) => error,
        }
    }
}

impl SubmissionService {
    // Keeps persistence inputs explicit; the fields map one-to-one to the submission record.
    #[allow(clippy::too_many_arguments)]
    async fn persist(
        &self,
        contest_id: i64,
        problem_id: i64,
        language: &str,
        source_size: i32,
        source_object_key: &str,
        source_sha256: &str,
        source_fingerprint: &str,
        source_simhash: i64,
        source_token_count: i32,
        client_request_key: Option<&str>,
        actor: &AuthUser,
        request_ip: IpAddr,
    ) -> Result<SubmitResponse, PersistFailure> {
        let mut transaction = self.database.begin().await.map_err(|error| {
            AppError::internal("begin submission transaction", error)
                .with_contest_id(contest_id)
                .with_user_id(actor.id)
        })?;
        let context =
            load_context_transaction(&mut transaction, contest_id, problem_id, actor.id).await?;
        require_language(&context.languages, language)?;
        enforce_rate_limit(&mut transaction, contest_id, context.team_id).await?;

        let command_ref = IdempotentFingerprint {
            problem_id,
            language: language.to_owned(),
            source_sha256: source_sha256.to_owned(),
        };
        let insert = sqlx::query_as::<_, (i64, OffsetDateTime)>(
            r#"
            INSERT INTO submissions
                (contest_id, problem_id, team_id, language, source_object_key,
                 source_size_bytes, source_sha256, source_fingerprint,
                 source_simhash, source_token_count, status, client_request_key)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'PENDING', $11)
            RETURNING id, submitted_at
            "#,
        )
        .bind(contest_id)
        .bind(problem_id)
        .bind(context.team_id)
        .bind(language)
        .bind(source_object_key)
        .bind(source_size)
        .bind(source_sha256)
        .bind(source_fingerprint)
        .bind(source_simhash)
        .bind(source_token_count)
        .bind(client_request_key)
        .fetch_one(&mut *transaction)
        .await;
        let (submission_id, submitted_at) = match insert {
            Ok(row) => row,
            // A twin with the same (team, key) won a concurrent race: replay
            // its row (or reject a content mismatch) instead of failing.
            Err(sqlx::Error::Database(error))
                if error.constraint().is_some_and(|constraint| {
                    constraint == "submissions_team_client_request_key_key"
                }) =>
            {
                let key = client_request_key.ok_or_else(|| {
                    AppError::internal_message(
                        "unique violation without an idempotency key",
                        "submissions_team_client_request_key_key",
                    )
                })?;
                transaction.rollback().await.map_err(|error| {
                    AppError::internal("roll back duplicate submission", error)
                        .with_contest_id(contest_id)
                        .with_user_id(actor.id)
                })?;
                // The violation proves a twin row exists; `None` here would
                // mean it vanished mid-flight, which is an internal error.
                return load_idempotent_replay(&self.database, context.team_id, key, &command_ref)
                    .await
                    .and_then(|replay| {
                        replay.map_or_else(
                            || {
                                Err(AppError::internal_message(
                                    "idempotent twin vanished after a unique violation",
                                    key.to_owned(),
                                ))
                            },
                            Ok,
                        )
                    })
                    .map_err(PersistFailure::RolledBack);
            }
            Err(error) => {
                return Err(PersistFailure::RolledBack(
                    AppError::internal("insert submission", error)
                        .with_contest_id(contest_id)
                        .with_user_id(actor.id),
                ));
            }
        };
        let judgement_id = Uuid::new_v4();
        sqlx::query("INSERT INTO judgements (id, submission_id) VALUES ($1, $2)")
            .bind(judgement_id)
            .bind(submission_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| {
                AppError::internal("insert initial judgement", error)
                    .with_contest_id(contest_id)
                    .with_submission_id(submission_id)
                    .with_judgement_id(judgement_id)
                    .with_user_id(actor.id)
            })?;
        let task = JudgeTask {
            schema_version: JUDGE_TASK_SCHEMA_VERSION,
            judgement_id,
            submission_id,
            problem_id,
            testdata_version: context.testdata_version,
            testdata_object_key: context.testdata_object_key,
            testdata_sha256: context.testdata_sha256,
            source_object_key: source_object_key.to_owned(),
            source_sha256: source_sha256.to_owned(),
            language: language.to_owned(),
            time_limit_ms: context.time_limit_ms,
            memory_limit_mb: context.memory_limit_mb,
            output_limit_kb: context.output_limit_kb,
            language_multiplier: language_multiplier(language),
            judge_mode: parse_judge_mode(&context.judge_mode)?,
            interactor_object_key: context.interactor_object_key.clone(),
            interactor_sha256: context.interactor_sha256.clone(),
        };
        task.validate().map_err(|error| {
            AppError::internal("validate generated judge task", error)
                .with_submission_id(submission_id)
                .with_judgement_id(judgement_id)
        })?;
        let payload = serde_json::to_string(&task).map_err(|error| {
            AppError::internal("serialize judge task", error)
                .with_submission_id(submission_id)
                .with_judgement_id(judgement_id)
        })?;
        sqlx::query(
            r#"
            INSERT INTO submission_outbox (judgement_id, submission_id, payload)
            VALUES ($1, $2, $3)
            "#,
        )
        .bind(judgement_id)
        .bind(submission_id)
        .bind(payload)
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            AppError::internal("enqueue judge task", error)
                .with_contest_id(contest_id)
                .with_submission_id(submission_id)
                .with_judgement_id(judgement_id)
                .with_user_id(actor.id)
        })?;
        sqlx::query(
            r#"
            INSERT INTO audit_logs
                (actor_user_id, action, target_type, target_id, request_ip, result)
            VALUES ($1, 'SUBMISSION_CREATED', 'SUBMISSION', $2, $3, 'success')
            "#,
        )
        .bind(actor.id)
        .bind(submission_id.to_string())
        .bind(request_ip.to_string())
        .execute(&mut *transaction)
        .await
        .map_err(|error| {
            AppError::internal("record submission audit", error)
                .with_contest_id(contest_id)
                .with_submission_id(submission_id)
                .with_user_id(actor.id)
        })?;
        if let Err(error) = transaction.commit().await {
            return Err(PersistFailure::Uncertain(
                AppError::internal("commit submission", error)
                    .with_contest_id(contest_id)
                    .with_submission_id(submission_id)
                    .with_user_id(actor.id),
            ));
        }
        // After the commit, as a hint only: a Redis blip must not turn an
        // accepted submission into a 500 (S1).
        crate::features::realtime::outbox::enqueue_optional(
            self.outbox.as_ref(),
            contest_id,
            "SUBMISSION_STATUS_CHANGED",
            "TEAM",
            Some(context.team_id),
            json!({
                "submissionId": submission_id,
                "judgementId": judgement_id,
                "status": "PENDING"
            }),
        )
        .await;
        Ok(SubmitResponse { submission_id, judgement_id, status: "PENDING", submitted_at })
    }
}

pub(super) fn language_multiplier(language: &str) -> f64 {
    match language {
        "java" => 2.0,
        "python" => 3.0,
        _ => 1.0,
    }
}

pub(super) fn parse_judge_mode(value: &str) -> Result<JudgeMode, AppError> {
    match value {
        "STANDARD" => Ok(JudgeMode::Standard),
        "INTERACTIVE" => Ok(JudgeMode::Interactive),
        "OUTPUT_ONLY" => Ok(JudgeMode::OutputOnly),
        invalid => Err(AppError::internal_message("invalid problems.judge_mode", invalid)),
    }
}

const SUBMISSION_CONTEXT_SQL: &str = r#"
    SELECT
        account.team_id,
        problem.time_limit_ms,
        problem.memory_limit_mb,
        problem.output_limit_kb,
        problem.languages,
        problem.judge_mode,
        problem.interactor_object_key,
        problem.interactor_sha256,
        version.version AS testdata_version,
        version.object_key AS testdata_object_key,
        version.sha256 AS testdata_sha256
    FROM team_accounts account
    JOIN teams team ON team.id = account.team_id AND team.deleted_at IS NULL
    JOIN contest_teams roster ON roster.team_id = team.id
    JOIN contests contest
      ON contest.id = roster.contest_id
     AND contest.deleted_at IS NULL
     AND contest.status = 'RUNNING'
     AND contest.start_at IS NOT NULL
     AND contest.end_at IS NOT NULL
     AND now() >= contest.start_at
     AND now() < contest.end_at
    JOIN contest_problems assignment ON assignment.contest_id = contest.id
    JOIN problems problem
      ON problem.id = assignment.problem_id AND problem.deleted_at IS NULL
    JOIN problem_testdata_versions version
      ON version.problem_id = problem.id
     AND version.version = problem.testdata_version
     AND version.object_key = problem.testdata_object_key
     AND version.sha256 = problem.testdata_sha256
    WHERE account.user_id = $1 AND contest.id = $2 AND problem.id = $3
"#;

async fn load_context_pool(
    database: &PgPool,
    contest_id: i64,
    problem_id: i64,
    user_id: i64,
) -> Result<SubmissionContext, AppError> {
    sqlx::query_as::<_, SubmissionContext>(SUBMISSION_CONTEXT_SQL)
        .bind(user_id)
        .bind(contest_id)
        .bind(problem_id)
        .fetch_optional(database)
        .await
        .map_err(|error| {
            AppError::internal("validate submission context", error)
                .with_contest_id(contest_id)
                .with_user_id(user_id)
        })?
        .ok_or_else(submission_not_allowed)
}

async fn load_context_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    contest_id: i64,
    problem_id: i64,
    user_id: i64,
) -> Result<SubmissionContext, AppError> {
    let query = format!(
        "{SUBMISSION_CONTEXT_SQL} FOR SHARE OF account, team, roster, contest, assignment, problem, version"
    );
    sqlx::query_as::<_, SubmissionContext>(sqlx::AssertSqlSafe(query))
        .bind(user_id)
        .bind(contest_id)
        .bind(problem_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|error| {
            AppError::internal("revalidate locked submission context", error)
                .with_contest_id(contest_id)
                .with_user_id(user_id)
        })?
        .ok_or_else(submission_not_allowed)
}

async fn enforce_rate_limit(
    transaction: &mut Transaction<'_, Postgres>,
    contest_id: i64,
    team_id: i64,
) -> Result<(), AppError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(team_id)
        .execute(&mut **transaction)
        .await
        .map_err(|error| {
            AppError::internal("lock team submission rate limit", error).with_contest_id(contest_id)
        })?;
    let recent = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT count(*) FROM submissions
        WHERE contest_id = $1 AND team_id = $2
          AND submitted_at > now() - interval '1 minute'
        "#,
    )
    .bind(contest_id)
    .bind(team_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(|error| {
        AppError::internal("check submission rate limit", error).with_contest_id(contest_id)
    })?;
    if recent >= SUBMISSION_LIMIT_PER_MINUTE {
        Err(AppError::too_many_requests(
            "SUBMISSION_RATE_LIMITED",
            "This team has submitted too many times; try again later",
        ))
    } else {
        Ok(())
    }
}

fn require_language(languages_json: &str, language: &str) -> Result<(), AppError> {
    let languages: Vec<String> = serde_json::from_str(languages_json)
        .map_err(|error| AppError::internal("parse problem language configuration", error))?;
    if languages.iter().any(|allowed| allowed == language) {
        Ok(())
    } else {
        Err(AppError::conflict(
            "LANGUAGE_NOT_ALLOWED",
            "The selected language is not enabled for this problem",
        ))
    }
}

fn submission_not_allowed() -> AppError {
    AppError::conflict(
        "SUBMISSION_NOT_ALLOWED",
        "The contest, roster, problem, or test-data state does not allow this submission",
    )
}

fn rejudge_submission_not_found() -> AppError {
    AppError::not_found("SUBMISSION_NOT_FOUND", "Submission was not found")
}

mod rejudge;
#[cfg(test)]
mod tests;
