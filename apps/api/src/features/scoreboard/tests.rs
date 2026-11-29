use std::cmp::Ordering;
use std::time::Duration as StdDuration;

use redis::AsyncCommands;
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::features::{
    auth::model::{AuthUser, UserType},
    scoreboard::{
        ScoreboardCache,
        projection::rebuild_cell,
        redis_state::{load_cell_replay_rows, load_contest_replay_rows},
    },
};

use crate::features::scoreboard::helpers::{
    apply_scoreboard_filter, assemble, compare_rows, csv_field, is_penalized_rejection,
    score_submissions, to_csv,
};
use crate::features::scoreboard::model::{
    CellRow, RosterRow, ScoreboardProblem, ScoreboardRow, SubmissionScoreRow,
    ValidatedScoreboardQuery, ValidatedSnapshotSelector,
};
use crate::features::scoreboard::service::ScoreboardService;

#[test]
fn scoreboard_csv_blocks_spreadsheet_formulas() {
    assert_eq!(csv_field("=cmd()"), "'=cmd()");
    assert_eq!(csv_field("+1"), "'+1");
    assert_eq!(csv_field("A,B"), "\"A,B\"");
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn public_freeze_hides_late_acceptance_while_admin_sees_true_board(pool: PgPool) {
    let now = OffsetDateTime::now_utc();
    let start_at = now - Duration::hours(2);
    let freeze_at = start_at + Duration::hours(1);
    let end_at = now + Duration::hours(1);
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests
            (name, status, visibility, start_at, freeze_at, end_at)
        VALUES ('Frozen Board', 'RUNNING', 'PUBLIC', $1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(start_at)
    .bind(freeze_at)
    .bind(end_at)
    .fetch_one(&pool)
    .await
    .expect("insert contest");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('board-a', 'Board A') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert problem");
    sqlx::query(
        "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order) VALUES ($1, $2, 'A', 1)",
    )
    .bind(contest_id)
    .bind(problem_id)
    .execute(&pool)
    .await
    .expect("assign problem");
    let mut teams = Vec::new();
    for (name, participation_type) in
        [("Official, Team", "OFFICIAL"), ("Star Team", "STAR"), ("Practice Team", "PRACTICE")]
    {
        let team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams (name, school) VALUES ($1, 'XCPC University') RETURNING id",
        )
        .bind(name)
        .fetch_one(&pool)
        .await
        .expect("insert team");
        sqlx::query(
            r#"
            INSERT INTO contest_teams
                (contest_id, team_id, participation_type, group_name)
            VALUES ($1, $2, $3, 'East')
            "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .bind(participation_type)
        .execute(&pool)
        .await
        .expect("roster team");
        teams.push(team_id);
    }
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        teams[0],
        start_at + Duration::minutes(10),
        "WRONG_ANSWER",
    )
    .await;
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        teams[0],
        start_at + Duration::minutes(50),
        "ACCEPTED",
    )
    .await;
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        teams[1],
        start_at + Duration::minutes(70),
        "ACCEPTED",
    )
    .await;
    let mut transaction = pool.begin().await.expect("begin projection transaction");
    rebuild_cell(&mut transaction, contest_id, teams[0], problem_id)
        .await
        .expect("project official team");
    rebuild_cell(&mut transaction, contest_id, teams[1], problem_id)
        .await
        .expect("project star team");
    transaction.commit().await.expect("commit projections");

    let service = ScoreboardService::new(pool.clone());
    let query = || ValidatedScoreboardQuery { group_name: None, participation_type: None };
    let public = service.public(contest_id, query()).await.expect("load public board");
    assert!(public.frozen);
    assert_eq!(public.rows.len(), 3);
    assert_eq!(public.rows[0].team_id, teams[0]);
    assert_eq!((public.rows[0].solved_count, public.rows[0].penalty_minutes), (1, 70));
    assert_eq!(public.rows[0].official_rank, Some(1));
    assert!(public.rows[0].problems[0].first_blood);
    assert_eq!(public.problems[0].first_blood_team_id, Some(teams[0]));
    assert_eq!(public.rows[1].solved_count, 0);
    assert_eq!(public.rows[2].solved_count, 0);

    let admin_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO users (username, password_hash, display_name, user_type)
        VALUES ('snapshot-root', 'test-only-hash', 'Snapshot Root', 'SUPER_ADMIN')
        RETURNING id
        "#,
    )
    .fetch_one(&pool)
    .await
    .expect("insert snapshot creator");
    let admin = AuthUser {
        id: admin_id,
        username: "root".to_owned(),
        display_name: "Root".to_owned(),
        user_type: UserType::SuperAdmin,
        permissions: Vec::new(),
        password_reset_required: false,
    };
    let true_board = service.admin(contest_id, &admin, query()).await.expect("load admin board");
    assert!(!true_board.frozen);
    assert_eq!(true_board.rows[0].team_id, teams[0]);
    assert_eq!(true_board.rows[1].team_id, teams[1]);
    assert_eq!(true_board.rows[1].solved_count, 1);
    assert_eq!(true_board.rows[1].official_rank, None);
    assert_eq!(true_board.rows[2].team_id, teams[2]);
    let csv = to_csv(&true_board);
    assert!(csv.contains("\"Official, Team\""));
    assert!(csv.contains("+1@50"));
    let snapshot_selector = || ValidatedSnapshotSelector {
        variant: "PUBLIC",
        query: ValidatedScoreboardQuery {
            group_name: Some("East".to_owned()),
            participation_type: None,
        },
    };
    let first_snapshot = service
        .create_snapshot(
            contest_id,
            &admin,
            "127.0.0.1".parse().expect("loopback IP"),
            snapshot_selector(),
        )
        .await
        .expect("create first immutable snapshot");
    let second_snapshot = service
        .create_snapshot(
            contest_id,
            &admin,
            "127.0.0.1".parse().expect("loopback IP"),
            snapshot_selector(),
        )
        .await
        .expect("create second immutable snapshot");
    assert_eq!((first_snapshot.version, second_snapshot.version), (1, 2));
    assert_eq!(first_snapshot.payload_sha256.len(), 64);
    assert_eq!(first_snapshot.payload["frozen"], true);
    let latest = service
        .latest_snapshot(contest_id, &admin, snapshot_selector())
        .await
        .expect("load latest immutable snapshot");
    assert_eq!(latest.id, second_snapshot.id);
    let snapshot_audits = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_logs WHERE action = 'SCOREBOARD_SNAPSHOT_CREATED' AND actor_user_id = $1",
    )
    .bind(admin.id)
    .fetch_one(&pool)
    .await
    .expect("count snapshot audits");
    assert_eq!(snapshot_audits, 2);
    let mutation = sqlx::query("UPDATE scoreboard_snapshots SET frozen = false WHERE id = $1")
        .bind(first_snapshot.id)
        .execute(&pool)
        .await;
    assert!(mutation.is_err(), "database must reject snapshot mutation");
    let accepted_submission_id = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT submission.id
        FROM submissions submission
        JOIN judgements judgement ON judgement.submission_id = submission.id
        WHERE submission.contest_id = $1
          AND submission.team_id = $2
          AND submission.problem_id = $3
          AND judgement.active_marker IS TRUE
          AND judgement.verdict = 'ACCEPTED'
        "#,
    )
    .bind(contest_id)
    .bind(teams[0])
    .bind(problem_id)
    .fetch_one(&pool)
    .await
    .expect("find accepted submission for rejudge");
    sqlx::query(
        r#"
        UPDATE judgements
        SET superseded = true, active_marker = NULL
        WHERE submission_id = $1 AND active_marker IS TRUE
        "#,
    )
    .bind(accepted_submission_id)
    .execute(&pool)
    .await
    .expect("supersede accepted judgement");
    sqlx::query(
        r#"
        INSERT INTO judgements (id, submission_id, verdict, completed_at)
        VALUES ($1, $2, 'WRONG_ANSWER', now())
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(accepted_submission_id)
    .execute(&pool)
    .await
    .expect("insert replacement judgement");
    let mut transaction = pool.begin().await.expect("begin rejudge projection");
    rebuild_cell(&mut transaction, contest_id, teams[0], problem_id)
        .await
        .expect("rebuild rejudged scoreboard cell");
    transaction.commit().await.expect("commit rejudge projection");
    let rolled_back = service
        .admin(contest_id, &admin, query())
        .await
        .expect("load scoreboard after AC rollback");
    assert_eq!(rolled_back.rows[0].team_id, teams[1]);
    assert_eq!(rolled_back.rows[0].solved_count, 1);
    assert!(
        !rolled_back.rows[0].problems[0].first_blood,
        "a star team must not inherit first blood when the official solve is rejudged away"
    );
    assert_eq!(
        rolled_back.problems[0].first_blood_team_id, None,
        "first blood is reserved for official teams"
    );
    let official = rolled_back
        .rows
        .iter()
        .find(|row| row.team_id == teams[0])
        .expect("official team remains on board");
    assert_eq!((official.solved_count, official.penalty_minutes), (0, 0));
    assert_eq!(official.problems[0].wrong_attempts, 2);
    let persisted_snapshot = service
        .latest_snapshot(contest_id, &admin, snapshot_selector())
        .await
        .expect("snapshot survives live rejudge");
    assert_eq!(persisted_snapshot.payload["rows"][0]["teamId"], teams[0]);
    assert_eq!(persisted_snapshot.payload["rows"][0]["solvedCount"], 1);

    let stars = service
        .public(
            contest_id,
            ValidatedScoreboardQuery {
                group_name: Some("East".to_owned()),
                participation_type: Some("STAR".to_owned()),
            },
        )
        .await
        .expect("filter star board");
    assert_eq!(stars.rows.len(), 1);
    assert_eq!(stars.rows[0].team_id, teams[1]);
    assert_eq!(stars.rows[0].solved_count, 0);

    if let Ok(redis_url) = std::env::var("PROJECT_BALLOON_TEST_REDIS_URL") {
        let cache = ScoreboardCache::connect(
            &redis_url,
            StdDuration::from_secs(300),
            StdDuration::from_millis(500),
        )
        .await
        .expect("connect scoreboard test Redis");
        let cached_service = ScoreboardService::new(pool.clone()).with_cache(cache);
        let first = cached_service
            .admin(contest_id, &admin, query())
            .await
            .expect("populate scoreboard cache");
        let hit = cached_service
            .admin(contest_id, &admin, query())
            .await
            .expect("read scoreboard cache hit");
        assert_eq!(hit.generated_at, first.generated_at);

        let client = redis::Client::open(redis_url).expect("open scoreboard test Redis");
        let mut redis =
            client.get_multiplexed_async_connection().await.expect("connect Redis recovery probe");
        let _: () = redis.flushdb().await.expect("clear scoreboard test Redis");
        let rebuilt_after_clear = cached_service
            .admin(contest_id, &admin, query())
            .await
            .expect("rebuild cleared scoreboard cache from PostgreSQL");
        assert_ne!(rebuilt_after_clear.generated_at, first.generated_at);
        assert_eq!(rebuilt_after_clear.rows.len(), first.rows.len());

        sqlx::query("UPDATE teams SET name = 'Renamed Official Team' WHERE id = $1")
            .bind(teams[0])
            .execute(&pool)
            .await
            .expect("rename team and bump scoreboard revision");
        let rebuilt = cached_service
            .admin(contest_id, &admin, query())
            .await
            .expect("bypass stale revision cache");
        assert_ne!(rebuilt.generated_at, first.generated_at);
        assert_eq!(
            rebuilt
                .rows
                .iter()
                .find(|row| row.team_id == teams[0])
                .expect("renamed team remains visible")
                .team_name,
            "Renamed Official Team"
        );
    }
}

#[test]
fn icpc_frozen_score_uses_the_assigned_problem_maximum() {
    let start = OffsetDateTime::UNIX_EPOCH;
    let cells = score_submissions(
        start,
        "ICPC",
        "BEST",
        vec![SubmissionScoreRow {
            submission_id: 1,
            team_id: 7,
            problem_id: 10,
            submitted_at: start + Duration::minutes(5),
            verdict: "ACCEPTED".to_owned(),
            score_milli: 100_000,
            max_score_milli: 250_000,
        }],
    );
    assert_eq!(cells[0].score_milli, 250_000);
}

#[test]
fn same_second_ties_use_team_name_for_rank_and_team_id_for_first_blood() {
    let solved_at =
        OffsetDateTime::from_unix_timestamp(1_750_000_000).expect("fixed scoreboard timestamp");
    let board = assemble(
        1,
        "ADMIN",
        false,
        solved_at,
        "ICPC".to_owned(),
        "BEST".to_owned(),
        vec![ScoreboardProblem {
            problem_id: 10,
            alias: "A".to_owned(),
            display_order: 1,
            first_blood_team_id: None,
            first_blood_at: None,
        }],
        vec![
            // Rank ties break by name (P3-022): "Alpha" outranks "Beta" even
            // with the lower id sorting later.
            RosterRow {
                team_id: 20,
                team_name: "Alpha".to_owned(),
                school: None,
                participation_type: "OFFICIAL".to_owned(),
                group_name: None,
                team_star: false,
            },
            RosterRow {
                team_id: 10,
                team_name: "Beta".to_owned(),
                school: None,
                participation_type: "OFFICIAL".to_owned(),
                group_name: None,
                team_star: false,
            },
        ],
        vec![
            CellRow {
                team_id: 20,
                problem_id: 10,
                wrong_attempts: 0,
                solved: true,
                solved_at: Some(solved_at),
                penalty_minutes: 60,
                score_milli: 100_000,
            },
            CellRow {
                team_id: 10,
                problem_id: 10,
                wrong_attempts: 0,
                solved: true,
                solved_at: Some(solved_at),
                penalty_minutes: 60,
                score_milli: 100_000,
            },
        ],
    );
    assert_eq!(board.rows[0].team_id, 20, "rank ties break by team name (P3-022)");
    assert_eq!(board.rows[0].rank, 1);
    assert!(!board.rows[0].problems[0].first_blood);
    // The first-blood fact is independent of the rank order: for a same-second
    // solve it still falls back to the lowest team id, so team 10 — ranked
    // second by name — owns it.
    assert_eq!(board.problems[0].first_blood_team_id, Some(10));
    assert!(board.rows[1].problems[0].first_blood);
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn first_blood_skips_a_star_team_that_solved_first(pool: PgPool) {
    // Docs: "First Blood is tracked per problem for official non-star teams
    // only." A STAR team can solve earliest and still must not take the honour —
    // the official team that solves later owns it (P1-25 kept as a gate).
    let now = OffsetDateTime::now_utc();
    let start_at = now - Duration::hours(2);
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at)
        VALUES ('Star First Blood', 'RUNNING', 'PRIVATE', $1)
        RETURNING id
        "#,
    )
    .bind(start_at)
    .fetch_one(&pool)
    .await
    .expect("insert contest");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('fb-star', 'First Blood Star') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert problem");
    sqlx::query(
        "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order) VALUES ($1, $2, 'A', 1)",
    )
    .bind(contest_id)
    .bind(problem_id)
    .execute(&pool)
    .await
    .expect("assign problem");
    let mut teams = Vec::new();
    for (name, participation_type) in [("Star Team", "STAR"), ("Official Team", "OFFICIAL")] {
        let team_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO teams (name, school) VALUES ($1, 'XCPC University') RETURNING id",
        )
        .bind(name)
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
        teams.push(team_id);
    }
    // The STAR team solves ten minutes before the official team.
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        teams[0],
        start_at + Duration::minutes(10),
        "ACCEPTED",
    )
    .await;
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        teams[1],
        start_at + Duration::minutes(20),
        "ACCEPTED",
    )
    .await;
    let mut transaction = pool.begin().await.expect("begin projection transaction");
    rebuild_cell(&mut transaction, contest_id, teams[0], problem_id)
        .await
        .expect("project star team");
    rebuild_cell(&mut transaction, contest_id, teams[1], problem_id)
        .await
        .expect("project official team");
    transaction.commit().await.expect("commit projections");

    let board = ScoreboardService::new(pool.clone())
        .public(contest_id, ValidatedScoreboardQuery { group_name: None, participation_type: None })
        .await
        .expect("load public board");
    assert_eq!(
        board.problems[0].first_blood_team_id,
        Some(teams[1]),
        "the official team owns first blood even though the star team solved first"
    );
    let star_row =
        board.rows.iter().find(|row| row.team_id == teams[0]).expect("star row stays on the board");
    assert!(
        !star_row.problems[0].first_blood,
        "a star team must never carry the first-blood marker"
    );
    let official_row = board
        .rows
        .iter()
        .find(|row| row.team_id == teams[1])
        .expect("official row stays on the board");
    assert!(official_row.problems[0].first_blood);
}

async fn insert_scored_submission(
    pool: &PgPool,
    contest_id: i64,
    problem_id: i64,
    team_id: i64,
    submitted_at: OffsetDateTime,
    verdict: &str,
) {
    let submission_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO submissions
            (contest_id, problem_id, team_id, language, source_object_key,
             source_size_bytes, source_sha256, status, verdict, submitted_at, judged_at)
        VALUES ($1, $2, $3, 'cpp', $4, 10, $5, 'COMPLETED', $6, $7, now())
        RETURNING id
        "#,
    )
    .bind(contest_id)
    .bind(problem_id)
    .bind(team_id)
    .bind(format!("scoreboard/{team_id}/{}.cpp", Uuid::new_v4()))
    .bind("c".repeat(64))
    .bind(verdict)
    .bind(submitted_at)
    .fetch_one(pool)
    .await
    .expect("insert scored submission");
    sqlx::query(
        r#"
        INSERT INTO judgements (id, submission_id, verdict, completed_at)
        VALUES ($1, $2, $3, now())
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(submission_id)
    .bind(verdict)
    .execute(pool)
    .await
    .expect("insert scored judgement");
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn projection_replay_rows_decode_completed_judgements(pool: PgPool) {
    // Regression guard for P0-04: both score columns are `integer` in
    // PostgreSQL while the replay code decodes `i64`. A missing `::bigint`
    // cast made every non-empty cell fail to decode, so the rebuild/rejudge
    // recovery paths never worked. The old tests only covered empty cells.
    let start_at = OffsetDateTime::now_utc() - Duration::hours(1);
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, scoring_mode)
        VALUES ('Replay Decode', 'RUNNING', 'PRIVATE', $1, 'ICPC')
        RETURNING id
        "#,
    )
    .bind(start_at)
    .fetch_one(&pool)
    .await
    .expect("insert contest");
    let team_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO teams (name) VALUES ('Replay Decode Team') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert team");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('replay-decode', 'Replay Decode') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert problem");
    sqlx::query(
        "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')",
    )
    .bind(contest_id)
    .bind(team_id)
    .execute(&pool)
    .await
    .expect("roster team");
    sqlx::query(
        "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order) VALUES ($1, $2, 'A', 1)",
    )
    .bind(contest_id)
    .bind(problem_id)
    .execute(&pool)
    .await
    .expect("assign problem");
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        team_id,
        start_at + Duration::minutes(10),
        "WRONG_ANSWER",
    )
    .await;
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        team_id,
        start_at + Duration::minutes(30),
        "ACCEPTED",
    )
    .await;

    let cell_rows = load_cell_replay_rows(&pool, contest_id, team_id, problem_id)
        .await
        .expect("decode a cell with completed judgements");
    assert_eq!(cell_rows.len(), 2);
    assert_eq!(cell_rows[1].1, "ACCEPTED");
    assert_eq!(cell_rows[1].2, 0, "judgements.score_milli must decode as bigint");

    let contest_rows = load_contest_replay_rows(&pool, contest_id, None)
        .await
        .expect("decode a contest with completed judgements");
    assert_eq!(contest_rows.len(), 2);
    assert_eq!(
        contest_rows[0].6, 100_000,
        "contest_problems.max_score_milli must decode through the bigint cast"
    );
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn public_board_stays_frozen_after_the_contest_ends(pool: PgPool) {
    // P0-06: freeze is defined by `freeze_at` alone. The public board must not
    // thaw at `end_at` / ENDED; only an explicit Resolver reveal may unfreeze it.
    let now = OffsetDateTime::now_utc();
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at)
        VALUES ('Ended Frozen Board', 'ENDED', 'PRIVATE', $1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(now - Duration::hours(2))
    .bind(now - Duration::hours(1))
    .bind(now - Duration::minutes(30))
    .fetch_one(&pool)
    .await
    .expect("insert ended contest");

    let board = ScoreboardService::new(pool.clone())
        .public(contest_id, ValidatedScoreboardQuery { group_name: None, participation_type: None })
        .await
        .expect("load public board");
    assert!(board.frozen, "the public board must remain frozen after the contest ends");
}

/// Inserts a super admin and returns it as an authenticated actor.
async fn insert_super_admin(pool: &PgPool, username: &str) -> AuthUser {
    let id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO users (username, password_hash, display_name, user_type)
        VALUES ($1, 'test-only-hash', 'Reveal Root', 'SUPER_ADMIN')
        RETURNING id
        "#,
    )
    .bind(username)
    .fetch_one(pool)
    .await
    .expect("insert super admin");
    AuthUser {
        id,
        username: username.to_owned(),
        display_name: "Reveal Root".to_owned(),
        user_type: UserType::SuperAdmin,
        permissions: Vec::new(),
        password_reset_required: false,
    }
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn reveal_publishes_the_final_board_and_is_idempotent(pool: PgPool) {
    // The explicit unfreeze: the board is frozen at `freeze_at`, the contest
    // ends, and only the audited reveal publishes the hidden acceptances.
    let now = OffsetDateTime::now_utc();
    let start_at = now - Duration::hours(3);
    let freeze_at = now - Duration::hours(2);
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at)
        VALUES ('Revealed Board', 'ENDED', 'PUBLIC', $1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(start_at)
    .bind(freeze_at)
    .bind(now - Duration::hours(1))
    .fetch_one(&pool)
    .await
    .expect("insert ended contest");
    let team_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO teams (name) VALUES ('Reveal Team') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert team");
    let problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('reveal-a', 'Reveal A') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert problem");
    // A second problem keeps the assertion honest: a repeated acceptance on the
    // same problem still counts as one solved problem, so a separate problem is
    // what makes the post-freeze acceptance visible as a new solve.
    let late_problem_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems (slug, title) VALUES ('reveal-b', 'Reveal B') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert late problem");
    sqlx::query(
        "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')",
    )
    .bind(contest_id)
    .bind(team_id)
    .execute(&pool)
    .await
    .expect("roster team");
    sqlx::query(
        "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order) VALUES ($1, $2, 'A', 1), ($1, $3, 'B', 2)",
    )
    .bind(contest_id)
    .bind(problem_id)
    .bind(late_problem_id)
    .execute(&pool)
    .await
    .expect("assign problems");
    insert_scored_submission(
        &pool,
        contest_id,
        problem_id,
        team_id,
        start_at + Duration::minutes(30),
        "ACCEPTED",
    )
    .await;
    insert_scored_submission(
        &pool,
        contest_id,
        late_problem_id,
        team_id,
        freeze_at + Duration::minutes(30),
        "ACCEPTED",
    )
    .await;
    let mut transaction = pool.begin().await.expect("begin projection transaction");
    rebuild_cell(&mut transaction, contest_id, team_id, problem_id).await.expect("project cell");
    rebuild_cell(&mut transaction, contest_id, team_id, late_problem_id)
        .await
        .expect("project late cell");
    transaction.commit().await.expect("commit projection");

    let admin = insert_super_admin(&pool, "reveal-root").await;
    let service = ScoreboardService::new(pool.clone());
    let query = || ValidatedScoreboardQuery { group_name: None, participation_type: None };

    let frozen = service.public(contest_id, query()).await.expect("load frozen board");
    assert!(frozen.frozen);
    assert_eq!(frozen.rows[0].solved_count, 1, "the post-freeze acceptance must stay hidden");

    let revealed = service
        .reveal(contest_id, &admin, "127.0.0.1".parse().expect("loopback IP"), query())
        .await
        .expect("reveal public board");
    assert!(!revealed.frozen);
    assert_eq!(revealed.rows[0].solved_count, 2, "reveal publishes the final ranking");

    let public = service.public(contest_id, query()).await.expect("load revealed board");
    assert!(!public.frozen, "the reveal is durable for every public reader");
    assert_eq!(public.rows[0].solved_count, 2);

    let audit_count = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM audit_logs WHERE action = 'SCOREBOARD_REVEALED' AND target_id = $1",
            )
            .bind(contest_id.to_string())
            .fetch_one(&pool)
            .await
            .expect("count reveal audits")
        }
    };
    assert_eq!(audit_count().await, 1);

    let again = service
        .reveal(contest_id, &admin, "127.0.0.1".parse().expect("loopback IP"), query())
        .await
        .expect("repeat reveal is idempotent");
    assert!(!again.frozen);
    assert_eq!(audit_count().await, 1, "a repeated reveal must not duplicate the audit entry");
    let revealed_by = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT scoreboard_revealed_by_user_id FROM contests WHERE id = $1",
    )
    .bind(contest_id)
    .fetch_one(&pool)
    .await
    .expect("load reveal actor");
    assert_eq!(revealed_by, Some(admin.id));
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn reveal_requires_an_ended_contest(pool: PgPool) {
    // Publishing the final ranking while the contest is still running would
    // leak hidden submissions mid-competition, so ENDED is mandatory.
    let now = OffsetDateTime::now_utc();
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at)
        VALUES ('Running Board', 'RUNNING', 'PUBLIC', $1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(now - Duration::hours(2))
    .bind(now - Duration::hours(1))
    .bind(now + Duration::hours(1))
    .fetch_one(&pool)
    .await
    .expect("insert running contest");
    let admin = insert_super_admin(&pool, "reveal-running").await;
    let error = ScoreboardService::new(pool.clone())
        .reveal(
            contest_id,
            &admin,
            "127.0.0.1".parse().expect("loopback IP"),
            ValidatedScoreboardQuery { group_name: None, participation_type: None },
        )
        .await
        .expect_err("a running contest must not reveal");
    assert_eq!(error.code(), "SCOREBOARD_REVEAL_REQUIRES_ENDED");
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn reveal_requires_a_freeze_milestone(pool: PgPool) {
    // Without `freeze_at` nothing was ever hidden, so there is no reveal to do.
    let now = OffsetDateTime::now_utc();
    let contest_id = sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, end_at)
        VALUES ('Unfrozen Board', 'ENDED', 'PUBLIC', $1, $2)
        RETURNING id
        "#,
    )
    .bind(now - Duration::hours(2))
    .bind(now - Duration::hours(1))
    .fetch_one(&pool)
    .await
    .expect("insert contest without a freeze time");
    let admin = insert_super_admin(&pool, "reveal-unfrozen").await;
    let error = ScoreboardService::new(pool.clone())
        .reveal(
            contest_id,
            &admin,
            "127.0.0.1".parse().expect("loopback IP"),
            ValidatedScoreboardQuery { group_name: None, participation_type: None },
        )
        .await
        .expect_err("a contest without a freeze time must not reveal");
    assert_eq!(error.code(), "SCOREBOARD_NOT_FROZEN");
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires a PostgreSQL server named by DATABASE_URL"]
async fn rebuild_cell_with_zero_submissions_writes_clean_cells(pool: PgPool) {
    for scoring_mode in ["ICPC", "OI"] {
        let contest_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO contests (name, status, visibility, start_at, scoring_mode)
            VALUES ($1, 'RUNNING', 'PRIVATE', date_trunc('second', now()) - interval '1 hour', $2)
            RETURNING id
            "#,
        )
        .bind(format!("Empty Board {scoring_mode}"))
        .bind(scoring_mode)
        .fetch_one(&pool)
        .await
        .expect("insert contest");
        let team_id =
            sqlx::query_scalar::<_, i64>("INSERT INTO teams (name) VALUES ($1) RETURNING id")
                .bind(format!("Empty Board Team {scoring_mode}"))
                .fetch_one(&pool)
                .await
                .expect("insert team");
        let problem_id = sqlx::query_scalar::<_, i64>(
            "INSERT INTO problems (slug, title) VALUES ($1, $2) RETURNING id",
        )
        .bind(format!("empty-board-{}", scoring_mode.to_lowercase()))
        .bind(format!("Empty Board {scoring_mode}"))
        .fetch_one(&pool)
        .await
        .expect("insert problem");
        sqlx::query(
            "INSERT INTO contest_teams (contest_id, team_id, participation_type) VALUES ($1, $2, 'OFFICIAL')",
        )
        .bind(contest_id)
        .bind(team_id)
        .execute(&pool)
        .await
        .expect("roster team");
        sqlx::query(
            "INSERT INTO contest_problems (contest_id, problem_id, alias, display_order) VALUES ($1, $2, 'A', 1)",
        )
        .bind(contest_id)
        .bind(problem_id)
        .execute(&pool)
        .await
        .expect("assign problem");

        let mut transaction = pool.begin().await.expect("begin empty projection");
        rebuild_cell(&mut transaction, contest_id, team_id, problem_id).await.unwrap_or_else(
            |error| {
                panic!("rebuild_cell with zero submissions must not fail ({scoring_mode}): {error}")
            },
        );
        transaction.commit().await.expect("commit empty projection");

        let cell = sqlx::query_as::<_, (bool, i32, i64, i32)>(
            r#"
            SELECT solved, wrong_attempts, penalty_minutes, score_milli
            FROM contest_scoreboard_cells
            WHERE contest_id = $1 AND team_id = $2 AND problem_id = $3
            "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .bind(problem_id)
        .fetch_one(&pool)
        .await
        .expect("load empty cell");
        assert_eq!((cell.0, cell.1, cell.2, cell.3), (false, 0, 0, 0), "{scoring_mode}");
        let row = sqlx::query_as::<_, (i32, i64, i64)>(
            r#"
            SELECT solved_count, penalty_minutes, total_score_milli
            FROM contest_scoreboard_rows
            WHERE contest_id = $1 AND team_id = $2
            "#,
        )
        .bind(contest_id)
        .bind(team_id)
        .fetch_one(&pool)
        .await
        .expect("load empty row");
        assert_eq!((row.0, row.1, row.2), (0, 0, 0), "{scoring_mode}");
    }
}

#[test]
fn icpc_penalty_counts_penalized_rejections_and_stops_after_the_accept() {
    let start = OffsetDateTime::UNIX_EPOCH;
    let submission = |id: i64, minutes: i64, verdict: &str| SubmissionScoreRow {
        submission_id: id,
        team_id: 1,
        problem_id: 10,
        submitted_at: start + Duration::minutes(minutes),
        verdict: verdict.to_owned(),
        score_milli: 0,
        max_score_milli: 100_000,
    };
    let cells = score_submissions(
        start,
        "ICPC",
        "BEST",
        vec![
            submission(1, 5, "WRONG_ANSWER"),
            submission(2, 20, "COMPILE_ERROR"),
            submission(3, 45, "TIME_LIMIT_EXCEEDED"),
            submission(4, 100, "ACCEPTED"),
            submission(5, 150, "WRONG_ANSWER"),
        ],
    );
    assert_eq!(cells.len(), 1);
    let cell = &cells[0];
    assert!(cell.solved);
    assert_eq!(cell.solved_at, Some(start + Duration::minutes(100)));
    assert_eq!(cell.wrong_attempts, 2, "compile errors must not count as penalties");
    assert_eq!(cell.penalty_minutes, 100 + 20 * 2);
    assert_eq!(cell.score_milli, 100_000);
}

#[test]
fn non_icpc_cells_follow_the_aggregation_rule() {
    let start = OffsetDateTime::UNIX_EPOCH;
    let submission = |id: i64, minutes: i64, score_milli: i32| SubmissionScoreRow {
        submission_id: id,
        team_id: 1,
        problem_id: 10,
        submitted_at: start + Duration::minutes(minutes),
        verdict: "ACCEPTED".to_owned(),
        score_milli,
        max_score_milli: 100_000,
    };
    // LAST aggregation replaces the cell on every submission.
    let cells = score_submissions(
        start,
        "OI",
        "LAST",
        vec![submission(1, 10, 40_000), submission(2, 20, 10_000)],
    );
    assert_eq!(cells[0].score_milli, 10_000);
    assert_eq!(cells[0].wrong_attempts, 2);
    assert_eq!(cells[0].penalty_minutes, 0);
    assert!(!cells[0].solved);
    // BEST aggregation keeps the highest score and solves when it reaches the max.
    let cells = score_submissions(
        start,
        "IOI",
        "BEST",
        vec![submission(1, 10, 40_000), submission(2, 20, 100_000), submission(3, 30, 30_000)],
    );
    assert_eq!(cells[0].score_milli, 100_000);
    assert!(cells[0].solved);
    assert_eq!(cells[0].solved_at, Some(start + Duration::minutes(20)));
}

#[test]
fn penalized_rejection_whitelist_is_exact() {
    for verdict in [
        "WRONG_ANSWER",
        "TIME_LIMIT_EXCEEDED",
        "MEMORY_LIMIT_EXCEEDED",
        "RUNTIME_ERROR",
        "OUTPUT_LIMIT_EXCEEDED",
    ] {
        assert!(is_penalized_rejection(verdict), "{verdict} must count toward penalty");
    }
    for verdict in ["ACCEPTED", "COMPILE_ERROR", "SYSTEM_ERROR", "CANCELLED", ""] {
        assert!(!is_penalized_rejection(verdict), "{verdict} must not count toward penalty");
    }
}

fn tiebreak_row(
    team_id: i64,
    solved_count: i32,
    penalty_minutes: i64,
    last_solved_at: Option<OffsetDateTime>,
    total_score_milli: i64,
) -> ScoreboardRow {
    ScoreboardRow {
        rank: 0,
        official_rank: None,
        team_id,
        team_name: format!("Team {team_id}"),
        school: None,
        participation_type: "OFFICIAL".to_owned(),
        group_name: None,
        is_star: false,
        solved_count,
        penalty_minutes,
        total_score_milli,
        last_solved_at,
        problems: Vec::new(),
    }
}

#[test]
fn icpc_rows_rank_by_solves_then_penalty_then_last_solve_then_team_id() {
    let early = OffsetDateTime::from_unix_timestamp(60).expect("timestamp");
    let late = OffsetDateTime::from_unix_timestamp(120).expect("timestamp");
    assert_eq!(
        compare_rows(
            "ICPC",
            &tiebreak_row(1, 3, 500, Some(late), 0),
            &tiebreak_row(2, 2, 10, Some(early), 0)
        ),
        Ordering::Less
    );
    assert_eq!(
        compare_rows("ICPC", &tiebreak_row(1, 2, 90, None, 0), &tiebreak_row(2, 2, 120, None, 0)),
        Ordering::Less
    );
    assert_eq!(
        compare_rows(
            "ICPC",
            &tiebreak_row(1, 2, 100, Some(early), 0),
            &tiebreak_row(2, 2, 100, Some(late), 0)
        ),
        Ordering::Less
    );
    assert_eq!(
        compare_rows("ICPC", &tiebreak_row(2, 2, 100, None, 0), &tiebreak_row(1, 2, 100, None, 0)),
        Ordering::Greater
    );
}

#[test]
fn full_ties_break_by_team_name_case_insensitively_then_sensitively() {
    // Identical totals: the name decides, not the team id (P3-022).
    let mut beta = tiebreak_row(2, 2, 100, None, 0);
    beta.team_name = "beta".to_owned();
    let mut alpha = tiebreak_row(1, 2, 100, None, 0);
    alpha.team_name = "Alpha".to_owned();
    assert_eq!(compare_rows("ICPC", &beta, &alpha), Ordering::Greater);
    assert_eq!(compare_rows("ICPC", &alpha, &beta), Ordering::Less);

    // Case-insensitively equal names fall back to a case-sensitive compare.
    let mut titled = tiebreak_row(1, 1, 0, None, 0);
    titled.team_name = "Team".to_owned();
    let mut lower = tiebreak_row(2, 1, 0, None, 0);
    lower.team_name = "team".to_owned();
    assert_eq!(compare_rows("ICPC", &titled, &lower), Ordering::Less);

    // The same rule governs the non-ICPC branch.
    assert_eq!(compare_rows("OI", &beta, &alpha), Ordering::Greater);
}

#[test]
fn non_icpc_rows_rank_by_score_then_last_solve_then_team_id() {
    let early = OffsetDateTime::from_unix_timestamp(60).expect("timestamp");
    let late = OffsetDateTime::from_unix_timestamp(120).expect("timestamp");
    assert_eq!(
        compare_rows(
            "OI",
            &tiebreak_row(1, 0, 0, None, 90_000),
            &tiebreak_row(2, 0, 0, None, 30_000)
        ),
        Ordering::Less
    );
    assert_eq!(
        compare_rows(
            "IOI",
            &tiebreak_row(1, 0, 0, Some(early), 90_000),
            &tiebreak_row(2, 0, 0, Some(late), 90_000)
        ),
        Ordering::Less
    );
    assert_eq!(
        compare_rows(
            "IOI",
            &tiebreak_row(1, 0, 0, None, 90_000),
            &tiebreak_row(2, 0, 0, None, 90_000)
        ),
        Ordering::Less
    );
}

fn single_team_board(scoring_mode: &str) -> crate::features::scoreboard::ScoreboardResponse {
    assemble(
        1,
        "ADMIN",
        false,
        OffsetDateTime::UNIX_EPOCH,
        scoring_mode.to_owned(),
        "BEST".to_owned(),
        vec![ScoreboardProblem {
            problem_id: 10,
            alias: "A".to_owned(),
            display_order: 1,
            first_blood_team_id: None,
            first_blood_at: None,
        }],
        vec![RosterRow {
            team_id: 1,
            team_name: "Team".to_owned(),
            school: None,
            participation_type: "OFFICIAL".to_owned(),
            group_name: None,
            team_star: false,
        }],
        vec![CellRow {
            team_id: 1,
            problem_id: 10,
            wrong_attempts: 2,
            solved: true,
            solved_at: Some(OffsetDateTime::UNIX_EPOCH),
            penalty_minutes: 140,
            score_milli: 100_000,
        }],
    )
}

#[test]
fn scoreboard_filter_renumbers_ranks_and_official_ranks() {
    let mut filtered = single_team_board("ICPC");
    filtered.rows.push(tiebreak_row(2, 0, 0, None, 0));
    apply_scoreboard_filter(
        &mut filtered,
        &ValidatedScoreboardQuery { group_name: None, participation_type: None },
    );
    // Re-numbering starts at 1 even when the incoming ranks were unset.
    for (index, row) in filtered.rows.iter().enumerate() {
        assert_eq!(row.rank, u32::try_from(index + 1).expect("small board"));
    }
}

#[test]
fn to_csv_renders_solve_minutes_only_for_icpc_boards() {
    let icpc_csv = to_csv(&single_team_board("ICPC"));
    assert!(icpc_csv.starts_with("rank,officialRank,teamId,"), "{icpc_csv}");
    assert!(icpc_csv.contains("+2@100"), "ICPC cells must render attempts@minutes: {icpc_csv}");
    let oi_csv = to_csv(&single_team_board("OI"));
    // csv_field escapes the leading '+' to defuse spreadsheet formulas.
    assert!(oi_csv.contains(",'+2"), "non-ICPC cells must render attempts only: {oi_csv}");
    assert!(!oi_csv.contains("@-"), "non-ICPC cells must never render negative minutes: {oi_csv}");
}

#[test]
fn to_csv_renders_unsolved_attempts_escaped_and_zero_attempt_cells_blank() {
    let board = assemble(
        1,
        "ADMIN",
        false,
        OffsetDateTime::UNIX_EPOCH,
        "ICPC".to_owned(),
        "BEST".to_owned(),
        vec![ScoreboardProblem {
            problem_id: 10,
            alias: "A".to_owned(),
            display_order: 1,
            first_blood_team_id: None,
            first_blood_at: None,
        }],
        vec![
            RosterRow {
                team_id: 1,
                team_name: "Failed Twice".to_owned(),
                school: None,
                participation_type: "OFFICIAL".to_owned(),
                group_name: None,
                team_star: false,
            },
            RosterRow {
                team_id: 2,
                team_name: "Never Submitted".to_owned(),
                school: None,
                participation_type: "OFFICIAL".to_owned(),
                group_name: None,
                team_star: false,
            },
        ],
        vec![CellRow {
            team_id: 1,
            problem_id: 10,
            wrong_attempts: 2,
            solved: false,
            solved_at: None,
            penalty_minutes: 40,
            score_milli: 0,
        }],
    );
    let csv = to_csv(&board);
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), 3, "{csv}");
    // csv_field escapes the leading '-' of the unsolved marker like it does '+'.
    assert!(lines[1].contains(",'-2"), "unsolved attempts must render escaped -n: {csv}");
    assert!(lines[2].ends_with(','), "zero-attempt unsolved cell renders blank: {csv}");
}

#[test]
fn scoreboard_filter_applies_group_and_participation_and_reranks_officials() {
    let roster_row = |team_id: i64, participation: &str, group: &str| RosterRow {
        team_id,
        team_name: format!("Team {team_id}"),
        school: None,
        participation_type: participation.to_owned(),
        group_name: Some(group.to_owned()),
        team_star: false,
    };
    let solved = |team_id: i64, minutes: i64| CellRow {
        team_id,
        problem_id: 10,
        wrong_attempts: 1,
        solved: true,
        solved_at: Some(OffsetDateTime::UNIX_EPOCH + Duration::minutes(minutes)),
        penalty_minutes: minutes,
        score_milli: 100_000,
    };
    let mut board = assemble(
        1,
        "ADMIN",
        false,
        OffsetDateTime::UNIX_EPOCH,
        "ICPC".to_owned(),
        "BEST".to_owned(),
        vec![ScoreboardProblem {
            problem_id: 10,
            alias: "A".to_owned(),
            display_order: 1,
            first_blood_team_id: None,
            first_blood_at: None,
        }],
        vec![
            roster_row(1, "OFFICIAL", "East"),
            roster_row(2, "OFFICIAL", "West"),
            roster_row(3, "STAR", "East"),
            roster_row(4, "PRACTICE", "West"),
        ],
        vec![solved(1, 100), solved(2, 200), solved(3, 50)],
    );
    // The star team outranks officials on the raw board yet stays officially unranked.
    assert_eq!(
        board.rows.iter().map(|row| (row.team_id, row.rank, row.official_rank)).collect::<Vec<_>>(),
        vec![(3, 1, None), (1, 2, Some(1)), (2, 3, Some(2)), (4, 4, None)]
    );

    apply_scoreboard_filter(
        &mut board,
        &ValidatedScoreboardQuery { group_name: Some("East".to_owned()), participation_type: None },
    );
    assert_eq!(
        board.rows.iter().map(|row| (row.team_id, row.rank, row.official_rank)).collect::<Vec<_>>(),
        vec![(3, 1, None), (1, 2, Some(1))],
        "group filter must drop West rows and renumber official ranks from 1"
    );

    apply_scoreboard_filter(
        &mut board,
        &ValidatedScoreboardQuery {
            group_name: Some("East".to_owned()),
            participation_type: Some("STAR".to_owned()),
        },
    );
    assert_eq!(
        board.rows.iter().map(|row| (row.team_id, row.rank, row.official_rank)).collect::<Vec<_>>(),
        vec![(3, 1, None)],
        "star-only board must keep rank 1 with official_rank unset"
    );
}
