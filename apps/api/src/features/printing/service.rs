use std::{net::IpAddr, process::Stdio, time::Duration};

use bytes::Bytes;
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::{io::AsyncWriteExt, process::Command};
use uuid::Uuid;

use crate::{
    error::AppError,
    features::auth::model::{AuthUser, UserType},
    object_storage::ObjectStorageHandle,
    object_storage_cleanup::defer_failed_cleanup,
    state::AppState,
};

use crate::features::printing::model::{PrintRequestResponse, ValidatedContent};

pub struct PrintingService {
    database: PgPool,
    outbox: Option<crate::features::realtime::RealtimeOutbox>,
}

impl PrintingService {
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

    pub(super) async fn create(
        &self,
        contest_id: i64,
        command: ValidatedContent,
        actor: &AuthUser,
        ip: IpAddr,
        storage: &ObjectStorageHandle,
    ) -> Result<PrintRequestResponse, AppError> {
        if actor.user_type != UserType::Team {
            return Err(AppError::forbidden(
                "TEAM_ACCOUNT_REQUIRED",
                "Only a team can request printing",
            ));
        }
        let (team_id, _, _) = resolve_team(&self.database, contest_id, actor.id).await?;
        check_print_quota(&self.database, contest_id, team_id).await?;
        let pdf = render_pdf(&command.content).await?;
        // Validate against the rendered document rather than the line/column
        // estimate: CJK and wide glyphs make the estimate optimistic.
        let page_count = match crate::features::printing::model::count_pdf_pages(&pdf) {
            Some(pages) if pages > crate::features::printing::model::MAX_PAGES => {
                return Err(AppError::validation(
                    "content",
                    "renders to more A4 pages than a single print request allows",
                ));
            }
            Some(pages) => i32::try_from(pages)
                .map_err(|error| AppError::internal("convert rendered print page count", error))?,
            None => command.page_count,
        };
        let command = ValidatedContent { page_count, ..command };
        let object_key = format!("prints/{contest_id}/{team_id}/{}.pdf", Uuid::new_v4());
        storage
            .backend()
            .put(storage.source_bucket(), &object_key, Some("application/pdf"), pdf)
            .await
            .map_err(|error| AppError::internal("upload print PDF", error))?;
        let persisted = self
            .persist(contest_id, team_id, command, &object_key, actor, ip, storage.source_bucket())
            .await;
        if persisted.is_err()
            && let Err(cleanup_error) =
                storage.backend().delete(storage.source_bucket(), &object_key).await
        {
            defer_failed_cleanup(
                &self.database,
                storage.source_bucket(),
                &object_key,
                "PRINT_PDF_UPLOAD_COMPENSATION",
                cleanup_error.to_string(),
            )
            .await;
        }
        persisted.map(team_view)
    }

    // Persistence inputs mirror the print request and its audit fields.
    #[allow(clippy::too_many_arguments)]
    async fn persist(
        &self,
        contest_id: i64,
        expected_team_id: i64,
        command: ValidatedContent,
        object_key: &str,
        actor: &AuthUser,
        ip: IpAddr,
        bucket: &str,
    ) -> Result<PrintRequestResponse, AppError> {
        let mut tx = self
            .database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin print request", error))?;
        let (team_id, team_name, seat_no) = resolve_team_tx(&mut tx, contest_id, actor.id).await?;
        if team_id != expected_team_id {
            return Err(print_not_found());
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("printing:{contest_id}:{team_id}"))
            .execute(&mut *tx)
            .await
            .map_err(|error| AppError::internal("lock print quota", error))?;
        let (recent, total) = sqlx::query_as::<_, (bool, i64)>(
            r#"
            SELECT EXISTS (SELECT 1 FROM print_requests WHERE contest_id = $1 AND team_id = $2
                           AND created_at > now() - interval '10 minutes'),
                   (SELECT count(*) FROM print_requests WHERE contest_id = $1 AND team_id = $2)
        "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| AppError::internal("check print quota", error))?;
        if recent {
            return Err(AppError::too_many_requests(
                "PRINTING_RATE_LIMITED",
                "A team may print once every ten minutes",
            ));
        }
        if total >= 20 {
            return Err(AppError::conflict(
                "PRINTING_QUOTA_EXCEEDED",
                "A team may print at most 20 times per contest",
            ));
        }
        let id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO print_requests
                (contest_id, team_id, team_name, seat_no, content, content_hash, page_count,
                 status, pdf_object_key, pdf_bucket, requested_by, request_ip)
            VALUES ($1, $2, $3, $4, $5, $6, $7, 'QUEUED', $8, $9, $10, $11) RETURNING id
        "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .bind(team_name)
        .bind(seat_no)
        .bind(command.content)
        .bind(command.hash)
        .bind(command.page_count)
        .bind(object_key)
        .bind(bucket)
        .bind(actor.id)
        .bind(ip.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| AppError::internal("insert print request", error))?;
        audit(&mut tx, actor.id, "PRINTING_REQUESTED", id, ip).await?;
        tx.commit().await.map_err(|error| AppError::internal("commit print request", error))?;
        // Refresh hint only: enqueue after the commit (S1).
        event(self.outbox.as_ref(), contest_id, team_id, id, "QUEUED").await;
        load(&self.database, id).await
    }

    pub(super) async fn list_mine(
        &self,
        contest_id: i64,
        actor: &AuthUser,
    ) -> Result<Vec<PrintRequestResponse>, AppError> {
        if actor.user_type != UserType::Team {
            return Err(AppError::forbidden(
                "TEAM_ACCOUNT_REQUIRED",
                "Only a team can view team print requests",
            ));
        }
        sqlx::query_as::<_, PrintRequestResponse>(safe_sql!("{PRINT_REQUEST_SQL} JOIN team_accounts account ON account.team_id = request.team_id WHERE request.contest_id = $1 AND account.user_id = $2 ORDER BY request.created_at DESC LIMIT 100"))
            .bind(contest_id).bind(actor.id).fetch_all(&self.database).await
            .map(|rows| rows.into_iter().map(team_view).collect())
            .map_err(|error| AppError::internal("list team print requests", error))
    }

    pub(super) async fn list_all(
        &self,
        contest_id: i64,
        status: Option<String>,
        actor: &AuthUser,
    ) -> Result<Vec<PrintRequestResponse>, AppError> {
        // Global print operators serve every contest; contest managers only
        // their assigned ones — the contests policy layer decides (S5).
        crate::features::contests::policy::require_contest_manage_or_operator_pool(
            &self.database,
            contest_id,
            actor,
            crate::features::auth::permissions::PRINTING_MANAGE,
            print_not_found,
        )
        .await?;
        sqlx::query_as::<_, PrintRequestResponse>(safe_sql!("{PRINT_REQUEST_SQL} WHERE request.contest_id = $1 AND ($2::text IS NULL OR request.status = $2) ORDER BY request.created_at DESC LIMIT 1000"))
            .bind(contest_id).bind(status.as_deref()).fetch_all(&self.database).await
            .map_err(|error| AppError::internal("list print queue", error))
    }

    pub(super) async fn transition(
        &self,
        id: i64,
        action: &'static str,
        actor: &AuthUser,
        ip: IpAddr,
        reason: Option<String>,
    ) -> Result<PrintRequestResponse, AppError> {
        let mut tx = self
            .database
            .begin()
            .await
            .map_err(|error| AppError::internal("begin print transition", error))?;
        let (contest_id, team_id, status, delivery_in_progress) =
            sqlx::query_as::<_, (i64, i64, String, bool)>(
                r#"
                SELECT request.contest_id, request.team_id, request.status,
                       coalesce(request.delivery_lease_until > now(), false)
                FROM print_requests request
                JOIN contests contest
                    ON contest.id = request.contest_id AND contest.deleted_at IS NULL
                WHERE request.id = $1
                FOR UPDATE OF request
                "#,
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| AppError::internal("lock print request", error))?
            .ok_or_else(print_not_found)?;
        // Scope first, state second: an unauthorised caller learns nothing
        // about the request (S5 policy layer).
        crate::features::contests::policy::require_contest_manage_or_operator(
            &mut tx,
            contest_id,
            actor,
            crate::features::auth::permissions::PRINTING_MANAGE,
            print_not_found,
        )
        .await?;
        // A live delivery lease means a worker is mid-flight to CUPS. Clearing
        // the lease (RETRY) or cancelling underneath it let the same PDF reach
        // the printer twice, which is not something an operator can take back.
        if delivery_in_progress && (action == "RETRY" || (action == "CANCEL" && status == "QUEUED"))
        {
            return Err(AppError::conflict(
                "PRINTING_DELIVERY_IN_PROGRESS",
                "Print request is being submitted to CUPS; retry shortly",
            ));
        }
        let (next, failed_reason) = match action {
            "RETRY" if matches!(status.as_str(), "FAILED" | "QUEUED") => ("QUEUED", None),
            "CANCEL" if !matches!(status.as_str(), "COMPLETED" | "CANCELLED" | "REJECTED") => {
                ("CANCELLED", None)
            }
            "REJECT" if matches!(status.as_str(), "REQUESTED" | "QUEUED") => {
                let reason = sanitize_reason(reason)?;
                ("REJECTED", Some(reason))
            }
            _ => {
                return Err(AppError::conflict(
                    "PRINTING_STATE_CHANGED",
                    "Print request cannot perform this transition",
                ));
            }
        };
        sqlx::query(
            r#"
            UPDATE print_requests
            SET status = $2,
                failed_reason = $3,
                operator_user_id = $4,
                cancellation_pending = CASE WHEN $5 = 'CANCEL' AND cups_job_id IS NOT NULL
                    THEN true ELSE false END,
                printer_id = CASE WHEN $5 = 'RETRY' THEN NULL ELSE printer_id END,
                cups_job_id = CASE WHEN $5 = 'RETRY' THEN NULL ELSE cups_job_id END,
                submitted_at = CASE WHEN $5 = 'RETRY' THEN NULL ELSE submitted_at END,
                delivery_attempts = CASE WHEN $5 = 'RETRY' THEN 0 ELSE delivery_attempts END,
                delivery_lease_owner = CASE WHEN $5 = 'RETRY' THEN NULL ELSE delivery_lease_owner END,
                delivery_lease_until = CASE WHEN $5 = 'RETRY' THEN NULL ELSE delivery_lease_until END,
                last_delivery_error = NULL,
                updated_at = now(),
                version = version + 1
            WHERE id = $1
            "#,
        )
        .bind(id).bind(next).bind(failed_reason).bind(actor.id).bind(action).execute(&mut *tx).await
            .map_err(|error| AppError::internal("transition print request", error))?;
        audit(
            &mut tx,
            actor.id,
            match action {
                "RETRY" => "PRINTING_RETRIED",
                "CANCEL" => "PRINTING_CANCELLED",
                _ => "PRINTING_REJECTED",
            },
            id,
            ip,
        )
        .await?;
        tx.commit().await.map_err(|error| AppError::internal("commit print transition", error))?;
        // Refresh hint only: enqueue after the commit (S1).
        event(self.outbox.as_ref(), contest_id, team_id, id, next).await;
        load(&self.database, id).await
    }

    pub(super) async fn pdf(
        &self,
        id: i64,
        actor: &AuthUser,
        storage: &ObjectStorageHandle,
    ) -> Result<Bytes, AppError> {
        let (contest_id, team_id, bucket, key) =
            sqlx::query_as::<_, (i64, i64, Option<String>, Option<String>)>(
                "SELECT request.contest_id, request.team_id, request.pdf_bucket, request.pdf_object_key FROM print_requests request JOIN contests contest ON contest.id = request.contest_id AND contest.deleted_at IS NULL WHERE request.id = $1",
            )
            .bind(id)
            .fetch_optional(&self.database)
            .await
            .map_err(|error| AppError::internal("load print PDF metadata", error))?
            .ok_or_else(print_not_found)?;
        // Teams read their own rostered requests (list_mine semantics); staff
        // go through the contest policy layer — global print operators and
        // assigned contest managers (S5).
        if actor.user_type == UserType::Team {
            let own = sqlx::query_scalar::<_, bool>(
                r#"
                SELECT EXISTS (
                    SELECT 1
                    FROM team_accounts account
                    JOIN contest_teams roster ON roster.team_id = account.team_id
                    WHERE account.user_id = $1 AND account.team_id = $2 AND roster.contest_id = $3
                )
                "#,
            )
            .bind(actor.id)
            .bind(team_id)
            .bind(contest_id)
            .fetch_one(&self.database)
            .await
            .map_err(|error| AppError::internal("check print PDF owner", error))?;
            if !own {
                return Err(print_not_found());
            }
        } else {
            crate::features::contests::policy::require_contest_manage_or_operator_pool(
                &self.database,
                contest_id,
                actor,
                crate::features::auth::permissions::PRINTING_MANAGE,
                print_not_found,
            )
            .await?;
        }
        let bucket = bucket.ok_or_else(|| {
            AppError::conflict("PRINTING_PDF_NOT_READY", "Print PDF is not ready")
        })?;
        let key = key.ok_or_else(|| {
            AppError::conflict("PRINTING_PDF_NOT_READY", "Print PDF is not ready")
        })?;
        storage
            .backend()
            .get(&bucket, &key)
            .await
            .map_err(|error| AppError::internal("download print PDF", error))
    }
}

const PRINT_REQUEST_SQL: &str = r#"SELECT request.id, request.contest_id, request.team_id, request.team_name,
 request.seat_no, request.content_hash, request.page_count, request.status, request.printer_id,
 request.cups_job_id, request.requested_by AS requested_by_user_id, request.operator_user_id,
 request.completed_at, request.failed_reason, request.created_at, request.updated_at, request.version
 FROM print_requests request
 JOIN contests contest ON contest.id = request.contest_id AND contest.deleted_at IS NULL"#;

async fn resolve_team(
    database: &PgPool,
    contest_id: i64,
    user_id: i64,
) -> Result<(i64, String, Option<String>), AppError> {
    let mut tx = database
        .begin()
        .await
        .map_err(|error| AppError::internal("begin print team lookup", error))?;
    let row = resolve_team_tx(&mut tx, contest_id, user_id).await?;
    tx.commit().await.map_err(|error| AppError::internal("commit print team lookup", error))?;
    Ok(row)
}

async fn resolve_team_tx(
    tx: &mut Transaction<'_, Postgres>,
    contest_id: i64,
    user_id: i64,
) -> Result<(i64, String, Option<String>), AppError> {
    sqlx::query_as(
        r#"SELECT team.id, team.name, team.seat_no FROM team_accounts account
        JOIN teams team ON team.id = account.team_id AND team.deleted_at IS NULL
        JOIN contest_teams roster ON roster.team_id = team.id AND roster.contest_id = $2
        JOIN contests contest ON contest.id = roster.contest_id AND contest.deleted_at IS NULL
          AND contest.status IN ('RUNNING', 'PAUSED') WHERE account.user_id = $1"#,
    )
    .bind(user_id)
    .bind(contest_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|error| AppError::internal("resolve print team", error))?
    .ok_or_else(print_not_found)
}

async fn load(database: &PgPool, id: i64) -> Result<PrintRequestResponse, AppError> {
    sqlx::query_as::<_, PrintRequestResponse>(safe_sql!(
        "{PRINT_REQUEST_SQL} WHERE request.id = $1"
    ))
    .bind(id)
    .fetch_optional(database)
    .await
    .map_err(|error| AppError::internal("load print request", error))?
    .ok_or_else(print_not_found)
}

async fn check_print_quota(
    database: &PgPool,
    contest_id: i64,
    team_id: i64,
) -> Result<(), AppError> {
    let (recent, total) = sqlx::query_as::<_, (bool, i64)>(
        "SELECT EXISTS (SELECT 1 FROM print_requests WHERE contest_id=$1 AND team_id=$2 AND created_at > now()-interval '10 minutes'), (SELECT count(*) FROM print_requests WHERE contest_id=$1 AND team_id=$2)",
    )
    .bind(contest_id)
    .bind(team_id)
    .fetch_one(database)
    .await
    .map_err(|error| AppError::internal("check print quota before rendering", error))?;
    if recent {
        return Err(AppError::too_many_requests(
            "PRINTING_RATE_LIMITED",
            "A team may print once every ten minutes",
        ));
    }
    if total >= 20 {
        return Err(AppError::conflict(
            "PRINTING_QUOTA_EXCEEDED",
            "A team may print at most 20 times per contest",
        ));
    }
    Ok(())
}

async fn render_pdf(content: &str) -> Result<Bytes, AppError> {
    const GENERIC_PDF_PPD: &str = "/usr/share/ppd/cupsfilters/Generic-PDF_Printer-PDF.ppd";
    if !std::path::Path::new(GENERIC_PDF_PPD).is_file() {
        return Err(AppError::service_unavailable(
            "PDF_RENDERER_UNAVAILABLE",
            "generic CUPS PDF profile is not installed",
        ));
    }
    let mut child = Command::new("cupsfilter")
        .args([
            "-p",
            GENERIC_PDF_PPD,
            "-i",
            "text/plain",
            "-m",
            "application/pdf",
            "-o",
            "media=A4",
            "-o",
            "emit-jcl=false",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            AppError::service_unavailable(
                "PDF_RENDERER_UNAVAILABLE",
                if error.kind() == std::io::ErrorKind::NotFound {
                    "cupsfilter is not installed"
                } else {
                    "PDF renderer could not start"
                },
            )
        })?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::internal_message("open PDF renderer stdin", "missing pipe"))?;
    stdin
        .write_all(content.as_bytes())
        .await
        .map_err(|error| AppError::internal("write PDF renderer input", error))?;
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| {
            AppError::service_unavailable("PDF_RENDERER_TIMEOUT", "PDF rendering timed out")
        })?
        .map_err(|error| AppError::internal("wait for PDF renderer", error))?;
    if !output.status.success()
        || !output.stdout.starts_with(b"%PDF-")
        || output.stdout.len() > 5 * 1024 * 1024
    {
        return Err(AppError::service_unavailable("PDF_RENDER_FAILED", "PDF rendering failed"));
    }
    Ok(Bytes::from(output.stdout))
}

fn sanitize_reason(reason: Option<String>) -> Result<String, AppError> {
    let reason = reason
        .unwrap_or_default()
        .replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(255)
        .collect::<String>();
    if reason.is_empty() {
        Err(AppError::validation("reason", "must not be empty"))
    } else {
        Ok(reason)
    }
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    actor: i64,
    action: &str,
    id: i64,
    ip: IpAddr,
) -> Result<(), AppError> {
    sqlx::query("INSERT INTO audit_logs (actor_user_id, action, target_type, target_id, request_ip, result) VALUES ($1, $2, 'PRINT_REQUEST', $3, $4, 'success')")
        .bind(actor).bind(action).bind(id.to_string()).bind(ip.to_string()).execute(&mut **tx).await.map(|_| ())
        .map_err(|error| AppError::internal("record print audit", error))
}

async fn event(
    outbox: Option<&crate::features::realtime::RealtimeOutbox>,
    contest: i64,
    team: i64,
    id: i64,
    action: &str,
) {
    for (scope, recipient) in [("STAFF", None), ("TEAM", Some(team))] {
        // Best-effort refresh hint: failures are logged inside `enqueue_optional`.
        crate::features::realtime::outbox::enqueue_optional(
            outbox,
            contest,
            "PRINT_REQUEST_UPDATED",
            scope,
            recipient,
            json!({"printRequestId": id, "action": action}),
        )
        .await;
    }
}

fn print_not_found() -> AppError {
    AppError::not_found("PRINT_REQUEST_NOT_FOUND", "Print request was not found")
}

/// Team-facing projection of a print request (P3-030): the CUPS job id,
/// printer id, and CUPS-derived failure text never leave the operations
/// surface — the sanitized delivery errors can name intranet hosts. A
/// `REJECTED` request keeps its failure reason, because that text is written
/// by the rejecting operator specifically for the team to read.
fn team_view(mut row: PrintRequestResponse) -> PrintRequestResponse {
    row.cups_job_id = None;
    row.printer_id = None;
    if row.status != "REJECTED" {
        row.failed_reason = None;
    }
    row
}

pub(super) fn storage(state: &AppState) -> Result<&ObjectStorageHandle, AppError> {
    state.object_storage().ok_or_else(|| {
        AppError::service_unavailable(
            "OBJECT_STORAGE_UNAVAILABLE",
            "Object storage is not configured",
        )
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlx::PgPool;

    use bytes::Bytes;

    use crate::features::auth::model::{AuthUser, UserType};
    use crate::features::auth::permissions;
    use crate::features::printing::service::PrintingService;
    use crate::object_storage::{ObjectStorage, ObjectStorageError, ObjectStorageHandle};

    /// A storage backend the code under test must never reach: the scope gate
    /// sits before every object access, so a panic here means the gate leaked.
    struct UnreachableStorage;

    #[async_trait::async_trait]
    impl ObjectStorage for UnreachableStorage {
        async fn check_bucket(&self, _bucket: &str) -> Result<(), ObjectStorageError> {
            unreachable!("pdf scope gate must short-circuit before storage access")
        }
        async fn put(
            &self,
            _bucket: &str,
            _key: &str,
            _content_type: Option<&str>,
            _content: Bytes,
        ) -> Result<(), ObjectStorageError> {
            unreachable!("pdf scope gate must short-circuit before storage access")
        }
        async fn get(&self, _bucket: &str, _key: &str) -> Result<Bytes, ObjectStorageError> {
            unreachable!("pdf scope gate must short-circuit before storage access")
        }
        async fn delete(&self, _bucket: &str, _key: &str) -> Result<(), ObjectStorageError> {
            unreachable!("pdf scope gate must short-circuit before storage access")
        }
    }

    fn storage_handle() -> ObjectStorageHandle {
        ObjectStorageHandle::new(Arc::new(UnreachableStorage), "prints".to_owned())
    }

    fn staff(id: i64, username: &str, perms: &[&str]) -> AuthUser {
        AuthUser {
            id,
            username: username.to_owned(),
            display_name: username.to_owned(),
            user_type: UserType::Staff,
            permissions: perms.iter().map(|permission| (*permission).to_owned()).collect(),
            password_reset_required: false,
        }
    }

    fn team(id: i64, username: &str) -> AuthUser {
        AuthUser {
            id,
            username: username.to_owned(),
            display_name: username.to_owned(),
            user_type: UserType::Team,
            permissions: Vec::new(),
            password_reset_required: false,
        }
    }

    /// Seeds a contest rostered by one team with one queued print request
    /// (document rendered) and one pending request (no document yet), plus an
    /// assigned contest manager. Returns the ids in fixture order:
    /// `(contest_id, queued_request_id, pending_request_id, team_user_id,
    /// other_team_user_id, assigned_manager_id, outsider_id)`.
    #[allow(clippy::too_many_arguments)]
    async fn seed_queue(pool: &PgPool) -> (i64, i64, i64, i64, i64, i64, i64) {
        let contest_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO contests(name,status,visibility) VALUES('print policy contest','RUNNING','PRIVATE') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert contest");
        let team_user_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('print-team','hash','Print Team','TEAM') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert team user");
        let other_user_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('print-other','hash','Print Other','TEAM') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert other team user");
        let manager_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('print-manager','hash','Print Manager','STAFF') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert assigned manager");
        let outsider_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('print-outsider','hash','Print Outsider','STAFF') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert outsider");
        let team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams(name) VALUES('Print Team') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert team");
        let other_team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams(name) VALUES('Print Other') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert other team");
        for (user_id, linked_team_id) in [(team_user_id, team_id), (other_user_id, other_team_id)] {
            sqlx::query("INSERT INTO team_accounts(user_id,team_id) VALUES($1,$2)")
                .bind(user_id)
                .bind(linked_team_id)
                .execute(pool)
                .await
                .expect("link team account");
        }
        for linked_team_id in [team_id, other_team_id] {
            sqlx::query(
                "INSERT INTO contest_teams(contest_id,team_id,participation_type) VALUES($1,$2,'OFFICIAL')",
            )
            .bind(contest_id)
            .bind(linked_team_id)
            .execute(pool)
            .await
            .expect("roster team");
        }
        sqlx::query("INSERT INTO contest_management_assignments(user_id,contest_id) VALUES($1,$2)")
            .bind(manager_id)
            .bind(contest_id)
            .execute(pool)
            .await
            .expect("assign manager");
        // A queued request whose document already rendered: the pdf_shape
        // constraint demands pdf_object_key/pdf_bucket for any non-REQUESTED
        // status, mirroring the real persist() flow.
        let queued_request_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO print_requests
                (contest_id, team_id, team_name, content, content_hash, page_count, status,
                 pdf_object_key, pdf_bucket, requested_by, request_ip)
            VALUES ($1, $2, 'Print Team', 'hello',
                    'a94a8fe5ccb19ba61c4c0873d391e987982fbbd3a94a8fe5ccb19ba61c4c0873', 1,
                    'QUEUED', 'prints/policy/queued.pdf', 'prints', $3, '127.0.0.1')
            RETURNING id
            "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .bind(team_user_id)
        .fetch_one(pool)
        .await
        .expect("insert queued print request");
        // A still-pending request with no document yet: authorized callers
        // reach PRINTING_PDF_NOT_READY without touching object storage.
        let pending_request_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO print_requests
                (contest_id, team_id, team_name, content, content_hash, page_count, status,
                 requested_by, request_ip)
            VALUES ($1, $2, 'Print Team', 'hello',
                    'a94a8fe5ccb19ba61c4c0873d391e987982fbbd3a94a8fe5ccb19ba61c4c0873', 1,
                    'REQUESTED', $3, '127.0.0.1')
            RETURNING id
            "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .bind(team_user_id)
        .fetch_one(pool)
        .await
        .expect("insert pending print request");
        (
            contest_id,
            queued_request_id,
            pending_request_id,
            team_user_id,
            other_user_id,
            manager_id,
            outsider_id,
        )
    }

    #[sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
    async fn print_management_scope_follows_contest_policy(pool: PgPool) {
        let (
            contest_id,
            queued_request_id,
            pending_request_id,
            team_user_id,
            other_user_id,
            manager_id,
            outsider_id,
        ) = seed_queue(&pool).await;
        let service = PrintingService::new(pool.clone());
        let operator = staff(1, "print-operator", &[permissions::PRINTING_MANAGE]);
        let assigned_manager = staff(manager_id, "print-manager", &[permissions::CONTEST_MANAGE]);
        let unassigned_manager =
            staff(outsider_id, "print-outsider", &[permissions::CONTEST_MANAGE]);
        let plain_staff = staff(outsider_id, "print-outsider", &[]);
        let super_admin =
            AuthUser { user_type: UserType::SuperAdmin, ..staff(1, "print-root", &[]) };

        // list_all: global operator and assigned manager see the queue;
        // unassigned managers and plain staff get the feature 404.
        assert_eq!(
            service.list_all(contest_id, None, &operator).await.expect("operator list").len(),
            2
        );
        assert_eq!(
            service
                .list_all(contest_id, None, &assigned_manager)
                .await
                .expect("assigned manager list")
                .len(),
            2
        );
        assert_eq!(
            service
                .list_all(contest_id, None, &unassigned_manager)
                .await
                .expect_err("unassigned manager list")
                .code(),
            "PRINT_REQUEST_NOT_FOUND"
        );
        assert_eq!(
            service
                .list_all(contest_id, None, &plain_staff)
                .await
                .expect_err("plain staff list")
                .code(),
            "PRINT_REQUEST_NOT_FOUND"
        );
        assert_eq!(
            service.list_all(contest_id, None, &super_admin).await.expect("super admin list").len(),
            2
        );

        // transition: the assigned manager may cancel; the unassigned one 404s.
        let cancelled = service
            .transition(
                queued_request_id,
                "CANCEL",
                &assigned_manager,
                std::net::IpAddr::from([127, 0, 0, 1]),
                None,
            )
            .await
            .expect("assigned manager cancels");
        assert_eq!(cancelled.status, "CANCELLED");
        assert_eq!(
            service
                .transition(
                    queued_request_id,
                    "RETRY",
                    &unassigned_manager,
                    std::net::IpAddr::from([127, 0, 0, 1]),
                    None
                )
                .await
                .expect_err("unassigned manager transition")
                .code(),
            "PRINT_REQUEST_NOT_FOUND"
        );

        // pdf: team owner and operators pass the scope gate (bucket readiness
        // is the next check), other teams and unassigned staff 404 — the
        // storage stub proves the gate short-circuits before any object access,
        // even when the request already carries a rendered document.
        let storage = storage_handle();
        assert_eq!(
            service
                .pdf(pending_request_id, &team(team_user_id, "print-team"), &storage)
                .await
                .expect_err("owner pdf without a rendered document")
                .code(),
            "PRINTING_PDF_NOT_READY"
        );
        assert_eq!(
            service
                .pdf(pending_request_id, &team(other_user_id, "print-other"), &storage)
                .await
                .expect_err("other team pdf")
                .code(),
            "PRINT_REQUEST_NOT_FOUND"
        );
        assert_eq!(
            service
                .pdf(pending_request_id, &operator, &storage)
                .await
                .expect_err("operator pdf without a rendered document")
                .code(),
            "PRINTING_PDF_NOT_READY"
        );
        assert_eq!(
            service
                .pdf(pending_request_id, &unassigned_manager, &storage)
                .await
                .expect_err("unassigned manager pdf")
                .code(),
            "PRINT_REQUEST_NOT_FOUND"
        );
        assert_eq!(
            service
                .pdf(queued_request_id, &unassigned_manager, &storage)
                .await
                .expect_err("unassigned manager pdf of a rendered request")
                .code(),
            "PRINT_REQUEST_NOT_FOUND"
        );
    }
}

#[cfg(test)]
mod team_view_tests {
    use crate::features::printing::service::team_view;

    fn request(status: &str) -> crate::features::printing::model::PrintRequestResponse {
        use time::OffsetDateTime;
        crate::features::printing::model::PrintRequestResponse {
            id: 7,
            contest_id: 1,
            team_id: 2,
            team_name: Some("Team".into()),
            seat_no: Some("A-1".into()),
            content_hash: "hash".into(),
            page_count: 1,
            status: status.into(),
            printer_id: Some("xcpc-01".into()),
            cups_job_id: Some("cups-42".into()),
            requested_by_user_id: 3,
            operator_user_id: Some(4),
            completed_at: None,
            failed_reason: Some("cups: connection to 10.0.0.9:631 refused".into()),
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            version: 1,
        }
    }

    #[test]
    fn team_view_strips_cups_internals_but_keeps_operator_rejections() {
        let failed = team_view(request("FAILED"));
        assert_eq!(failed.cups_job_id, None);
        assert_eq!(failed.printer_id, None);
        assert_eq!(failed.failed_reason, None, "CUPS-derived text stays staff-only");

        let rejected = team_view(request("REJECTED"));
        assert_eq!(rejected.cups_job_id, None);
        assert_eq!(rejected.printer_id, None);
        assert!(
            rejected.failed_reason.is_some(),
            "an operator-authored rejection reason is team-facing"
        );
    }
}
