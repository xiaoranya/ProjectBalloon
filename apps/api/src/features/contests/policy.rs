//! The single policy layer for contest management scope (S5).
//!
//! Features ask "may this actor manage this contest?" here instead of
//! re-implementing the `contest_management_assignments` lookup inline. The
//! canonical predicate: super admins pass everywhere; staff holding
//! `CONTEST_MANAGE` pass only for contests assigned to them; everyone else
//! fails. Venue-level feature operators (judge workers, the print desk) are
//! intentionally *not* present in `contest_management_assignments` —
//! endpoints that serve them use [`require_contest_manage_or_operator`],
//! which lets a global operator permission stand in for the assignment.

use sqlx::{PgConnection, PgPool};

use crate::{
    error::AppError,
    features::auth::{model::AuthUser, permissions},
};

/// Whether `actor` holds management scope over `contest_id`: super admins
/// always, `CONTEST_MANAGE` holders only when the contest is in their
/// assignment list. Callers map `false` to their own feature's 404.
pub(crate) async fn has_contest_manage_scope(
    connection: &mut PgConnection,
    contest_id: i64,
    actor: &AuthUser,
) -> Result<bool, AppError> {
    if actor.is_super_admin() {
        return Ok(true);
    }
    if !actor.has_permission(permissions::CONTEST_MANAGE) {
        return Ok(false);
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM contest_management_assignments WHERE contest_id = $1 AND user_id = $2)",
    )
    .bind(contest_id)
    .bind(actor.id)
    .fetch_one(connection)
    .await
    .map_err(|error| AppError::internal("check contest management scope", error))
}

/// Pool convenience wrapper for callers outside a transaction.
pub(crate) async fn has_contest_manage_scope_pool(
    database: &PgPool,
    contest_id: i64,
    actor: &AuthUser,
) -> Result<bool, AppError> {
    let mut connection = database
        .acquire()
        .await
        .map_err(|error| AppError::internal("connect contest management scope check", error))?;
    has_contest_manage_scope(&mut connection, contest_id, actor).await
}

/// Gate: `not_found()` unless the actor holds contest management scope.
pub(crate) async fn require_contest_manage(
    connection: &mut PgConnection,
    contest_id: i64,
    actor: &AuthUser,
    not_found: impl Fn() -> AppError,
) -> Result<(), AppError> {
    if has_contest_manage_scope(connection, contest_id, actor).await? {
        Ok(())
    } else {
        Err(not_found())
    }
}

/// Same gate for venue-level feature operators: a held `operator_permission`
/// (e.g. `PRINTING_MANAGE`) stands in for the assignment, so the print desk
/// keeps serving every contest while unassigned contest managers stay
/// excluded from the ones that are not theirs.
pub(crate) async fn require_contest_manage_or_operator(
    connection: &mut PgConnection,
    contest_id: i64,
    actor: &AuthUser,
    operator_permission: &'static str,
    not_found: impl Fn() -> AppError,
) -> Result<(), AppError> {
    if actor.is_super_admin() || actor.has_permission(operator_permission) {
        return Ok(());
    }
    require_contest_manage(connection, contest_id, actor, not_found).await
}

/// Pool convenience wrapper for [`require_contest_manage_or_operator`].
pub(crate) async fn require_contest_manage_or_operator_pool(
    database: &PgPool,
    contest_id: i64,
    actor: &AuthUser,
    operator_permission: &'static str,
    not_found: impl Fn() -> AppError,
) -> Result<(), AppError> {
    let mut connection = database
        .acquire()
        .await
        .map_err(|error| AppError::internal("connect contest management scope check", error))?;
    require_contest_manage_or_operator(
        &mut connection,
        contest_id,
        actor,
        operator_permission,
        not_found,
    )
    .await
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;

    use crate::features::auth::model::{AuthUser, UserType};
    use crate::features::auth::permissions;
    use crate::features::contests::policy::{
        has_contest_manage_scope_pool, require_contest_manage_or_operator_pool,
    };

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

    async fn seed_contest_with_assignment(pool: &PgPool) -> (i64, i64, i64) {
        let contest_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO contests(name,status,visibility) VALUES('policy contest','DRAFT','PRIVATE') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert policy contest");
        let assigned_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('policy-assigned','hash','Policy Assigned','STAFF') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert assigned manager");
        let unassigned_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('policy-unassigned','hash','Policy Unassigned','STAFF') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .expect("insert unassigned manager");
        sqlx::query("INSERT INTO contest_management_assignments(user_id,contest_id) VALUES($1,$2)")
            .bind(assigned_id)
            .bind(contest_id)
            .execute(pool)
            .await
            .expect("assign manager");
        (contest_id, assigned_id, unassigned_id)
    }

    #[sqlx::test(migrations = "../../migrations")]
    #[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
    async fn contest_management_scope_follows_assignments(pool: PgPool) {
        let (contest_id, assigned_id, unassigned_id) = seed_contest_with_assignment(&pool).await;
        let assigned = staff(assigned_id, "policy-assigned", &[permissions::CONTEST_MANAGE]);
        let unassigned = staff(unassigned_id, "policy-unassigned", &[permissions::CONTEST_MANAGE]);
        let plain = staff(unassigned_id, "policy-unassigned", &[permissions::CLARIFICATION_MANAGE]);
        let super_admin = AuthUser {
            user_type: UserType::SuperAdmin,
            permissions: Vec::new(),
            ..staff(assigned_id, "policy-root", &[])
        };

        assert!(
            has_contest_manage_scope_pool(&pool, contest_id, &super_admin).await.expect("scope")
        );
        assert!(has_contest_manage_scope_pool(&pool, contest_id, &assigned).await.expect("scope"));
        assert!(
            !has_contest_manage_scope_pool(&pool, contest_id, &unassigned).await.expect("scope"),
            "an unassigned contest manager holds no scope"
        );
        assert!(
            !has_contest_manage_scope_pool(&pool, contest_id, &plain).await.expect("scope"),
            "operational permissions do not imply contest management scope"
        );

        let not_found = || crate::features::contests::helpers::contest_not_found();
        let error = require_contest_manage_or_operator_pool(
            &pool,
            contest_id,
            &unassigned,
            permissions::PRINTING_MANAGE,
            not_found,
        )
        .await
        .expect_err("an unassigned contest manager must stay excluded");
        assert_eq!(error.code(), "CONTEST_NOT_FOUND");
        require_contest_manage_or_operator_pool(
            &pool,
            contest_id,
            &assigned,
            permissions::PRINTING_MANAGE,
            not_found,
        )
        .await
        .expect("assigned contest manager passes");

        let operator = staff(assigned_id, "policy-operator", &[permissions::PRINTING_MANAGE]);
        require_contest_manage_or_operator_pool(
            &pool,
            contest_id + 1,
            &operator,
            permissions::PRINTING_MANAGE,
            not_found,
        )
        .await
        .expect("a global operator serves every contest, assigned or not");
    }
}
