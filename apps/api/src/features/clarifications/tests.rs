use std::net::{IpAddr, Ipv4Addr};

use sqlx::PgPool;

use crate::features::auth::model::{AuthUser, UserType};
use crate::features::clarifications::model::{AskRequest, ConvertRequest, ReplyRequest};
use crate::features::clarifications::service::ClarificationService;

#[test]
fn scope_problem_shape_and_reply_visibility_are_closed() {
    assert!(
        AskRequest { scope: "GENERAL".into(), problem_id: None, question: "Question".into() }
            .validate()
            .is_ok()
    );
    assert!(
        AskRequest { scope: "GENERAL".into(), problem_id: Some(1), question: "Question".into() }
            .validate()
            .is_err()
    );
    assert!(
        AskRequest { scope: "PROBLEM".into(), problem_id: None, question: "Question".into() }
            .validate()
            .is_err()
    );
    assert!(
        ReplyRequest {
            reply: "Answer".into(),
            visibility: "PUBLIC".into(),
            expected_version: None
        }
        .validate()
        .is_ok()
    );
    assert!(
        ReplyRequest {
            reply: "Answer".into(),
            visibility: "GLOBAL".into(),
            expected_version: None
        }
        .validate()
        .is_err()
    );
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn private_workflow_is_rate_limited_scoped_and_transactional(pool: PgPool) {
    let admin_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-root', 'test-hash', 'Clar Root', 'SUPER_ADMIN') RETURNING id",
    )
    .fetch_one(&pool).await.expect("insert clarification administrator");
    let team_user_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-team', 'test-hash', 'Clar Team', 'TEAM') RETURNING id",
    )
    .fetch_one(&pool).await.expect("insert clarification team account");
    let other_user_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-other', 'test-hash', 'Other Team', 'TEAM') RETURNING id",
    )
    .fetch_one(&pool).await.expect("insert other team account");
    let team_id =
        sqlx::query_scalar::<_, i64>("INSERT INTO teams (name) VALUES ('Clar Team') RETURNING id")
            .fetch_one(&pool)
            .await
            .expect("insert clarification team");
    let other_team_id =
        sqlx::query_scalar::<_, i64>("INSERT INTO teams (name) VALUES ('Other Team') RETURNING id")
            .fetch_one(&pool)
            .await
            .expect("insert other team");
    for (user_id, linked_team_id) in [(team_user_id, team_id), (other_user_id, other_team_id)] {
        sqlx::query("INSERT INTO team_accounts (user_id, team_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(linked_team_id)
            .execute(&pool)
            .await
            .expect("link clarification team account");
    }
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, end_at)
        VALUES ('Clarification Contest', 'RUNNING', 'PRIVATE',
                now() - interval '1 hour', now() + interval '1 hour') RETURNING id
    "#,
    )
    .fetch_one(&pool)
    .await
    .expect("insert clarification contest");
    for linked_team_id in [team_id, other_team_id] {
        sqlx::query("INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')")
            .bind(contest_id).bind(linked_team_id).execute(&pool).await
            .expect("roster clarification team");
    }
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('clar-a', 'Clar A') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert clarification problem");
    sqlx::query("INSERT INTO contest_problems (contest_id, problem_id, alias, display_order) VALUES ($1, $2, 'A', 1)")
        .bind(contest_id).bind(problem_id).execute(&pool).await
        .expect("assign clarification problem");
    let team = AuthUser {
        id: team_user_id,
        username: "clar-team".into(),
        display_name: "Clar Team".into(),
        user_type: UserType::Team,
        permissions: Vec::new(),
        password_reset_required: false,
    };
    let other = AuthUser {
        id: other_user_id,
        username: "clar-other".into(),
        display_name: "Other Team".into(),
        user_type: UserType::Team,
        permissions: Vec::new(),
        password_reset_required: false,
    };
    let admin = AuthUser {
        id: admin_id,
        username: "clar-root".into(),
        display_name: "Clar Root".into(),
        user_type: UserType::SuperAdmin,
        permissions: Vec::new(),
        password_reset_required: false,
    };
    let service = ClarificationService::new(pool.clone());
    let asked = service
        .ask(
            contest_id,
            AskRequest {
                scope: "PROBLEM".into(),
                problem_id: Some(problem_id),
                question: "Is input sorted?".into(),
            }
            .validate()
            .expect("valid clarification"),
            &team,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("ask clarification");
    assert_eq!(asked.problem_alias.as_deref(), Some("A"));
    assert_eq!(service.list_mine(contest_id, &team).await.expect("list mine").len(), 1);
    assert!(service.list_mine(contest_id, &other).await.expect("list other").is_empty());
    assert!(
        service
            .ask(
                contest_id,
                AskRequest { scope: "GENERAL".into(), problem_id: None, question: "Second".into() }
                    .validate()
                    .expect("valid second clarification"),
                &team,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            )
            .await
            .is_err()
    );
    let replied = service
        .reply(
            asked.id,
            ReplyRequest {
                reply: "No.".into(),
                visibility: "PRIVATE".into(),
                expected_version: None,
            }
            .validate()
            .expect("valid private reply"),
            &admin,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("reply privately");
    assert_eq!(replied.reply_visibility.as_deref(), Some("PRIVATE"));
    service
        .close(asked.id, &admin, IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .expect("close clarification");
    assert!(
        service
            .reply(
                asked.id,
                ReplyRequest {
                    reply: "Changed".into(),
                    visibility: "PUBLIC".into(),
                    expected_version: None
                }
                .validate()
                .expect("valid later reply"),
                &admin,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            )
            .await
            .is_err()
    );
    // Realtime events now flow through the Redis outbox; no DB assertion.
    let audit_count = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_logs WHERE target_type = 'CLARIFICATION' AND target_id = $1",
    )
    .bind(asked.id.to_string())
    .fetch_one(&pool)
    .await
    .expect("count clarification audits");
    assert_eq!(audit_count, 3);

    let public_question = service
        .ask(
            contest_id,
            AskRequest {
                scope: "GENERAL".into(),
                problem_id: None,
                question: "What is the rule?".into(),
            }
            .validate()
            .expect("valid public clarification"),
            &other,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("ask public clarification");
    service
        .reply(
            public_question.id,
            ReplyRequest {
                reply: "The public answer.".into(),
                visibility: "PUBLIC".into(),
                expected_version: None,
            }
            .validate()
            .expect("valid public reply"),
            &admin,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("reply publicly");
    let announcement = service
        .convert(
            public_question.id,
            ConvertRequest { title: None, body: None },
            &admin,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("convert public clarification");
    assert_eq!(announcement.source_clarification_id, Some(public_question.id));
    assert_eq!(announcement.body, "The public answer.");
    assert!(
        service
            .convert(
                public_question.id,
                ConvertRequest { title: None, body: None },
                &admin,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            )
            .await
            .is_err()
    );
    let linked = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT converted_announcement_id FROM clarifications WHERE id = $1",
    )
    .bind(public_question.id)
    .fetch_one(&pool)
    .await
    .expect("load converted link");
    assert_eq!(linked, Some(announcement.id));
}

/// P3-032: the single read must not 404 where `list_mine` returns the same
/// row — the asking team reads its own clarification, while other rostered
/// teams and unassigned staff stay excluded (S5 policy layer).
#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn single_clarification_read_is_scoped_like_list_mine(pool: PgPool) {
    let admin_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-get-root', 'test-hash', 'Clar Get Root', 'SUPER_ADMIN') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert administrator");
    let judge_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-get-judge', 'test-hash', 'Clar Get Judge', 'STAFF') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert judge operator");
    let manager_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-get-manager', 'test-hash', 'Clar Get Manager', 'STAFF') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert contest manager");
    let outsider_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-get-outsider', 'test-hash', 'Clar Get Outsider', 'STAFF') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert outsider manager");
    let team_user_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-get-team', 'test-hash', 'Clar Get Team', 'TEAM') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert team user");
    let other_user_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-get-other', 'test-hash', 'Clar Get Other', 'TEAM') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert other team user");
    let team_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO teams (name) VALUES ('Clar Get Team') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert team");
    let other_team_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO teams (name) VALUES ('Clar Get Other') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert other team");
    for (user_id, linked_team_id) in [(team_user_id, team_id), (other_user_id, other_team_id)] {
        sqlx::query("INSERT INTO team_accounts (user_id, team_id) VALUES ($1, $2)")
            .bind(user_id)
            .bind(linked_team_id)
            .execute(&pool)
            .await
            .expect("link team account");
    }
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, end_at)
        VALUES ('Clar Get Contest', 'RUNNING', 'PRIVATE',
                now() - interval '1 hour', now() + interval '1 hour') RETURNING id
    "#,
    )
    .fetch_one(&pool)
    .await
    .expect("insert contest");
    for linked_team_id in [team_id, other_team_id] {
        sqlx::query(
            "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')",
        )
        .bind(contest_id)
        .bind(linked_team_id)
        .execute(&pool)
        .await
        .expect("roster team");
    }
    sqlx::query("INSERT INTO contest_management_assignments (user_id, contest_id) VALUES ($1, $2)")
        .bind(manager_id)
        .bind(contest_id)
        .execute(&pool)
        .await
        .expect("assign contest manager");
    let clarification_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO clarifications
            (contest_id, team_id, team_name, scope, question, status, asked_by)
        VALUES ($1, $2, 'Clar Get Team', 'GENERAL', 'Is input sorted?', 'PENDING', $3)
        RETURNING id
        "#,
    )
    .bind(contest_id)
    .bind(team_id)
    .bind(team_user_id)
    .fetch_one(&pool)
    .await
    .expect("insert clarification");

    let user = |id: i64, username: &str, user_type: UserType, permissions: &[&str]| AuthUser {
        id,
        username: username.to_owned(),
        display_name: username.to_owned(),
        user_type,
        permissions: permissions.iter().map(|permission| (*permission).to_owned()).collect(),
        password_reset_required: false,
    };
    let asking_team = user(team_user_id, "clar-get-team", UserType::Team, &[]);
    let other_team = user(other_user_id, "clar-get-other", UserType::Team, &[]);
    let admin = user(admin_id, "clar-get-root", UserType::SuperAdmin, &[]);
    let judge = user(judge_id, "clar-get-judge", UserType::Staff, &["CLARIFICATION_MANAGE"]);
    let manager = user(manager_id, "clar-get-manager", UserType::Staff, &["CONTEST_MANAGE"]);
    let outsider = user(outsider_id, "clar-get-outsider", UserType::Staff, &["CONTEST_MANAGE"]);

    let service = ClarificationService::new(pool.clone());
    assert_eq!(
        service.get(clarification_id, &asking_team).await.expect("asking team read").id,
        clarification_id
    );
    assert_eq!(
        service.get(clarification_id, &admin).await.expect("super admin read").id,
        clarification_id
    );
    assert_eq!(
        service.get(clarification_id, &judge).await.expect("judge operator read").id,
        clarification_id
    );
    assert_eq!(
        service.get(clarification_id, &manager).await.expect("assigned manager read").id,
        clarification_id
    );
    for (actor, label) in
        [(&other_team, "other rostered team"), (&outsider, "unassigned contest manager")]
    {
        assert_eq!(
            service.get(clarification_id, actor).await.expect_err(label).code(),
            "CLARIFICATION_NOT_FOUND"
        );
    }
    assert_eq!(
        service.get(clarification_id + 10_000, &asking_team).await.expect_err("missing id").code(),
        "CLARIFICATION_NOT_FOUND"
    );
}

/// P3-031: a reply carrying a stale expectedVersion is rejected with 409
/// instead of silently overwriting the concurrent reply; `None` keeps the
/// legacy last-writer-wins behavior.
#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn reply_optimistic_lock_rejects_stale_versions(pool: PgPool) {
    let admin_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-lock-root', 'test-hash', 'Clar Lock Root', 'SUPER_ADMIN') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert administrator");
    let team_user_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('clar-lock-team', 'test-hash', 'Clar Lock Team', 'TEAM') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert team user");
    let team_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO teams (name) VALUES ('Clar Lock Team') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert team");
    sqlx::query("INSERT INTO team_accounts (user_id, team_id) VALUES ($1, $2)")
        .bind(team_user_id)
        .bind(team_id)
        .execute(&pool)
        .await
        .expect("link team account");
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, end_at)
        VALUES ('Clar Lock Contest', 'RUNNING', 'PRIVATE',
                now() - interval '1 hour', now() + interval '1 hour') RETURNING id
    "#,
    )
    .fetch_one(&pool)
    .await
    .expect("insert contest");
    sqlx::query(
        "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')",
    )
    .bind(contest_id)
    .bind(team_id)
    .execute(&pool)
    .await
    .expect("roster team");
    let admin = AuthUser {
        id: admin_id,
        username: "clar-lock-root".into(),
        display_name: "Clar Lock Root".into(),
        user_type: UserType::SuperAdmin,
        permissions: Vec::new(),
        password_reset_required: false,
    };
    let team = AuthUser {
        id: team_user_id,
        username: "clar-lock-team".into(),
        display_name: "Clar Lock Team".into(),
        user_type: UserType::Team,
        permissions: Vec::new(),
        password_reset_required: false,
    };
    let service = ClarificationService::new(pool.clone());
    let asked = service
        .ask(
            contest_id,
            AskRequest { scope: "GENERAL".into(), problem_id: None, question: "Lock?".into() }
                .validate()
                .expect("valid ask"),
            &team,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("ask");

    // The fresh row carries version 0; one unguarded reply moves it to 1.
    service
        .reply(
            asked.id,
            ReplyRequest {
                reply: "Unguarded.".into(),
                visibility: "PRIVATE".into(),
                expected_version: None,
            }
            .validate()
            .expect("valid reply"),
            &admin,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("unguarded reply");

    // Stale version: the row moved on since the operator loaded it.
    let error = service
        .reply(
            asked.id,
            ReplyRequest {
                reply: "Late.".into(),
                visibility: "PRIVATE".into(),
                expected_version: Some(0),
            }
            .validate()
            .expect("valid reply"),
            &admin,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect_err("stale version must be rejected");
    assert_eq!(error.code(), "CLARIFICATION_VERSION_STALE");

    // The current version replies cleanly.
    let current = service.get(asked.id, &admin).await.expect("load clarification");
    let replied = service
        .reply(
            asked.id,
            ReplyRequest {
                reply: "Current.".into(),
                visibility: "PRIVATE".into(),
                expected_version: Some(current.version),
            }
            .validate()
            .expect("valid reply"),
            &admin,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("current-version reply");
    assert_eq!(replied.reply.as_deref(), Some("Current."));
}
