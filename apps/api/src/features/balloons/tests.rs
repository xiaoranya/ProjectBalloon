use std::net::{IpAddr, Ipv4Addr};

use sqlx::PgPool;

use crate::features::auth::model::{AuthUser, UserType};
use crate::features::balloons::model::NoteRequest;
use crate::features::balloons::service::{
    BalloonService, validate_note, validate_reason, validate_status,
};

#[test]
fn balloon_input_domains_are_closed() {
    assert_eq!(
        validate_status(Some(" pending ".to_owned())).expect("status"),
        Some("PENDING".to_owned())
    );
    assert!(validate_status(Some("lost".to_owned())).is_err());
    assert!(validate_reason(Some("\n".to_owned())).is_err());
    assert_eq!(validate_note(Some("  note  ".to_owned())).expect("note"), Some("note".to_owned()));
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn balloon_workbench_enforces_claim_ownership_and_recovery(pool: PgPool) {
    let first_user = sqlx::query_scalar::<_, i64>("INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('balloon-one', 'hash', 'Balloon One', 'STAFF') RETURNING id")
        .fetch_one(&pool).await.expect("insert first balloon operator");
    let second_user = sqlx::query_scalar::<_, i64>("INSERT INTO users (username, password_hash, display_name, user_type) VALUES ('balloon-two', 'hash', 'Balloon Two', 'STAFF') RETURNING id")
        .fetch_one(&pool).await.expect("insert second balloon operator");
    let contest_id = sqlx::query_scalar::<_, i64>("INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at) VALUES ('Balloon Workbench', 'RUNNING', 'PRIVATE', now() - interval '1 hour', now() + interval '1 hour', now() + interval '2 hours') RETURNING id")
        .fetch_one(&pool).await.expect("insert balloon contest");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('balloon-a', 'Balloon A') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert balloon problem");
    let mut task_ids = Vec::new();
    for index in 1..=2 {
        let team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams (name, seat_no) VALUES ($1, $2) RETURNING id",
        )
        .bind(format!("Balloon Team {index}"))
        .bind(format!("A0{index}"))
        .fetch_one(&pool)
        .await
        .expect("insert balloon team");
        let submission_id = sqlx::query_scalar::<_, i64>("INSERT INTO submissions (contest_id, problem_id, team_id, language, source_object_key, source_size_bytes, source_sha256, status, verdict) VALUES ($1, $2, $3, 'cpp', $4, 10, $5, 'COMPLETED', 'ACCEPTED') RETURNING id")
            .bind(contest_id).bind(problem_id).bind(team_id)
            .bind(format!("sources/balloon-{index}.cpp")).bind(format!("{index}").repeat(64))
            .fetch_one(&pool).await.expect("insert balloon submission");
        let task_id = sqlx::query_scalar::<_, i64>("INSERT INTO balloon_tasks (contest_id, team_id, problem_id, submission_id, color, status, seat_no, team_name, problem_alias) VALUES ($1, $2, $3, $4, '#ff0000', 'PENDING', $5, $6, 'A') RETURNING id")
            .bind(contest_id).bind(team_id).bind(problem_id).bind(submission_id)
            .bind(format!("A0{index}")).bind(format!("Balloon Team {index}"))
            .fetch_one(&pool).await.expect("insert balloon task");
        task_ids.push(task_id);
    }
    let actor = |id, username: &str| AuthUser {
        id,
        username: username.to_owned(),
        display_name: username.to_owned(),
        user_type: UserType::Staff,
        permissions: vec!["BALLOON_MANAGE".to_owned()],
        password_reset_required: false,
    };
    let first = actor(first_user, "balloon-one");
    let second = actor(second_user, "balloon-two");
    let service = BalloonService::new(pool.clone());
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let claimed =
        service.transition(task_ids[0], "CLAIM", 0, None, &first, ip).await.expect("claim balloon");
    assert_eq!(claimed.status, "CLAIMED");
    let noted = service
        .note(
            task_ids[0],
            NoteRequest { expected_version: 1, note: Some("gate west".to_owned()) },
            &first,
            ip,
        )
        .await
        .expect("note balloon");
    // Another operator can take over and deliver a claimed task; the task
    // is re-assigned to whoever actually delivered it.
    let delivered = service
        .transition(task_ids[0], "DELIVER", noted.version, None, &second, ip)
        .await
        .expect("another operator delivers a claimed balloon");
    assert_eq!(delivered.status, "DELIVERED");
    assert_eq!(delivered.claimed_by_user_id, Some(second.id));

    let cancelled = service
        .transition(task_ids[1], "CANCEL", 0, Some("team absent".to_owned()), &second, ip)
        .await
        .expect("cancel balloon");
    let reopened = service
        .transition(task_ids[1], "REOPEN", cancelled.version, None, &second, ip)
        .await
        .expect("reopen balloon");
    assert_eq!(reopened.status, "PENDING");
    assert_eq!(reopened.reopened_count, 1);
    let stats = service.stats(contest_id, &first).await.expect("balloon stats");
    assert_eq!((stats.total, stats.pending, stats.delivered), (2, 1, 1));
    assert_eq!(service.list(contest_id, None, &first).await.expect("list balloons").len(), 2);
    // Realtime events now flow through the Redis outbox, so only the audit
    // trail remains observable in PostgreSQL.
    let audits = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_logs WHERE target_type = 'BALLOON_TASK'",
    )
    .fetch_one(&pool)
    .await
    .expect("count balloon side effects");
    assert_eq!(audits, 5);
}

/// P3-034: cancelling the earliest team's balloon must not drift first blood
/// to a later team — eligibility follows the underlying submission. P3-035: a
/// rejudged-away acceptance cancels the task (VERDICT_REVOKED), moves the
/// honour to the true earliest accepted submission, and a re-solved problem
/// revives the cancelled row instead of being swallowed by the unique index.
#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn first_blood_survives_cancellation_and_follows_revoked_verdicts(pool: PgPool) {
    let contest_id = sqlx::query_scalar::<_, i64>("INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at) VALUES ('Balloon First Blood', 'RUNNING', 'PRIVATE', now() - interval '2 hours', now() + interval '1 hour', now() + interval '3 hours') RETURNING id")
        .fetch_one(&pool).await.expect("insert contest");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('balloon-fb', 'Balloon FB') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert problem");
    sqlx::query(
        "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order, color) VALUES ($1, $2, 'A', 1, '#ff0000')",
    )
    .bind(contest_id)
    .bind(problem_id)
    .execute(&pool)
    .await
    .expect("assign problem");
    let mut teams = Vec::new();
    for index in 1..=2 {
        let team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams (name, seat_no) VALUES ($1, $2) RETURNING id",
        )
        .bind(format!("FB Team {index}"))
        .bind(format!("B0{index}"))
        .fetch_one(&pool)
        .await
        .expect("insert team");
        sqlx::query(
            "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')",
        )
        .bind(contest_id)
        .bind(team_id)
        .execute(&pool)
        .await
        .expect("roster team");
        // Team 1 solved 20 minutes ago, team 2 ten minutes ago.
        let submitted_ago = format!("{} minutes", 30 - index * 10);
        let submission_id = sqlx::query_scalar::<_, i64>("INSERT INTO submissions (contest_id, problem_id, team_id, language, source_object_key, source_size_bytes, source_sha256, status, verdict, submitted_at) VALUES ($1, $2, $3, 'cpp', $4, 10, $5, 'COMPLETED', 'ACCEPTED', now() - $6::interval) RETURNING id")
            .bind(contest_id).bind(problem_id).bind(team_id)
            .bind(format!("sources/fb-{index}.cpp")).bind("7".repeat(64))
            .bind(&submitted_ago)
            .fetch_one(&pool).await.expect("insert submission");
        teams.push((team_id, submission_id));
    }
    let (first_team, first_submission) = teams[0];
    let (second_team, second_submission) = teams[1];

    let generate = |pool: &PgPool, submission_id, team_id, accepted| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.expect("begin generation");
            let task_id = crate::features::balloons::generate_for_accepted(
                None,
                &mut tx,
                submission_id,
                contest_id,
                team_id,
                problem_id,
                accepted,
            )
            .await
            .expect("generate balloon");
            tx.commit().await.expect("commit generation");
            task_id
        }
    };

    let first_task = generate(&pool, first_submission, first_team, true)
        .await
        .expect("first task was created for the earliest accepted submission");
    let second_task = generate(&pool, second_submission, second_team, true)
        .await
        .expect("second task was created");
    let first_blood_of = |pool: &PgPool| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT id FROM balloon_tasks WHERE contest_id = $1 AND problem_id = $2 AND is_first_blood",
            )
            .bind(contest_id)
            .bind(problem_id)
            .fetch_one(&pool)
            .await
            .expect("load first blood task")
        }
    };
    assert_eq!(first_blood_of(&pool).await, Some(first_task));

    // Rejudge revokes the acceptance: the task is cancelled and the honour
    // moves to the genuinely accepted submission.
    sqlx::query("UPDATE submissions SET verdict = 'WRONG_ANSWER' WHERE id = $1")
        .bind(first_submission)
        .execute(&pool)
        .await
        .expect("revoke acceptance");
    generate(&pool, first_submission, first_team, false).await;
    assert_eq!(first_blood_of(&pool).await, Some(second_task));
    let (revoked_status, revoked_reason) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT status, cancelled_reason FROM balloon_tasks WHERE id = $1",
    )
    .bind(first_task)
    .fetch_one(&pool)
    .await
    .expect("load revoked task");
    assert_eq!(
        (revoked_status.as_str(), revoked_reason.as_deref()),
        ("CANCELLED", Some("VERDICT_REVOKED"))
    );

    // The revoked row does not block a genuine re-solve by the same team.
    sqlx::query("UPDATE submissions SET verdict = 'ACCEPTED' WHERE id = $1")
        .bind(first_submission)
        .execute(&pool)
        .await
        .expect("restore acceptance");
    let revived =
        generate(&pool, first_submission, first_team, true).await.expect("revived task id");
    assert_eq!(revived, first_task, "the verdict-revoked row must be revived");
    assert_eq!(first_blood_of(&pool).await, Some(first_task));

    // An operator cancelling the delivery leaves the honour in place.
    sqlx::query(
        "UPDATE balloon_tasks SET status = 'CANCELLED', cancelled_at = now(), cancelled_reason = 'OPERATOR', updated_at = now(), version = version + 1 WHERE id = $1",
    )
    .bind(first_task)
    .execute(&pool)
    .await
    .expect("cancel first task");
    generate(&pool, second_submission, second_team, true).await;
    assert_eq!(
        first_blood_of(&pool).await,
        Some(first_task),
        "a cancelled delivery must not drift first blood (P3-034)"
    );
    // And the operator-cancelled row still suppresses duplicate tasks.
    let again = generate(&pool, first_submission, first_team, true).await;
    assert_eq!(again, None, "an operator-cancelled decision is final");
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn star_balloon_never_takes_first_blood(pool: PgPool) {
    // Docs: first blood is tracked for official non-star teams only. A STAR team
    // that solves first still gets its balloon, but the honour waits for the
    // first official acceptance (P1-25 kept as a gate).
    let contest_id = sqlx::query_scalar::<_, i64>("INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at) VALUES ('Star Balloon FB', 'RUNNING', 'PRIVATE', now() - interval '2 hours', now() + interval '1 hour', now() + interval '3 hours') RETURNING id")
        .fetch_one(&pool).await.expect("insert contest");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('balloon-star-fb', 'Balloon Star FB') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert problem");
    sqlx::query(
        "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order, color) VALUES ($1, $2, 'A', 1, '#00ff00')",
    )
    .bind(contest_id)
    .bind(problem_id)
    .execute(&pool)
    .await
    .expect("assign problem");
    let mut teams = Vec::new();
    for (index, participation_type) in [(1, "STAR"), (2, "OFFICIAL")] {
        let team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams (name, seat_no) VALUES ($1, $2) RETURNING id",
        )
        .bind(format!("Star FB Team {index}"))
        .bind(format!("S0{index}"))
        .fetch_one(&pool)
        .await
        .expect("insert team");
        sqlx::query(
            "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, $3)",
        )
        .bind(contest_id)
        .bind(team_id)
        .bind(participation_type)
        .execute(&pool)
        .await
        .expect("roster team");
        // The star team (index 1) submitted 30 minutes ago, the official 20.
        let submitted_ago = format!("{} minutes", 40 - index * 10);
        let submission_id = sqlx::query_scalar::<_, i64>("INSERT INTO submissions (contest_id, problem_id, team_id, language, source_object_key, source_size_bytes, source_sha256, status, verdict, submitted_at) VALUES ($1, $2, $3, 'cpp', $4, 10, $5, 'COMPLETED', 'ACCEPTED', now() - $6::interval) RETURNING id")
            .bind(contest_id).bind(problem_id).bind(team_id)
            .bind(format!("sources/star-fb-{index}.cpp")).bind("8".repeat(64))
            .bind(&submitted_ago)
            .fetch_one(&pool).await.expect("insert submission");
        teams.push((team_id, submission_id));
    }
    let (star_team, star_submission) = teams[0];
    let (official_team, official_submission) = teams[1];

    let generate = |pool: &PgPool, submission_id, team_id| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.expect("begin generation");
            let task_id = crate::features::balloons::generate_for_accepted(
                None,
                &mut tx,
                submission_id,
                contest_id,
                team_id,
                problem_id,
                true,
            )
            .await
            .expect("generate balloon");
            tx.commit().await.expect("commit generation");
            task_id
        }
    };

    let star_task = generate(&pool, star_submission, star_team)
        .await
        .expect("the star team still gets its balloon");
    let star_first_blood =
        sqlx::query_scalar::<_, bool>("SELECT is_first_blood FROM balloon_tasks WHERE id = $1")
            .bind(star_task)
            .fetch_one(&pool)
            .await
            .expect("load star task");
    assert!(!star_first_blood, "a star team never takes the first-blood honour");

    let official_task = generate(&pool, official_submission, official_team)
        .await
        .expect("the official team gets its balloon");
    let honour = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM balloon_tasks WHERE contest_id = $1 AND problem_id = $2 AND is_first_blood",
    )
    .bind(contest_id)
    .bind(problem_id)
    .fetch_one(&pool)
    .await
    .expect("load first blood task");
    assert_eq!(honour, official_task, "the honour belongs to the first official acceptance");
}
