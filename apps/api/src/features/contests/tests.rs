use crate::features::auth::model::{AuthUser, UserType};
use crate::features::contests::model::{
    ContestSchedule, ContestStatus, ContestVisibility, ValidatedContestClone,
    ValidatedCreateContest,
};
use crate::features::contests::service::ContestService;
use sqlx::PgPool;
use std::net::{IpAddr, Ipv4Addr};
use time::{Duration, OffsetDateTime};

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn competition_mode_rejects_overlapping_schedules(pool: PgPool) {
    let service = ContestService::new(pool).with_competition_mode(true);
    let start = OffsetDateTime::now_utc() + Duration::hours(1);
    let schedule = |offset_minutes| ContestSchedule {
        start_at: start + Duration::minutes(offset_minutes),
        freeze_at: start + Duration::minutes(offset_minutes + 30),
        end_at: start + Duration::minutes(offset_minutes + 60),
    };
    service
        .create(
            ValidatedCreateContest {
                name: "Test round".into(),
                visibility: ContestVisibility::Private,
                schedule: Some(schedule(0)),
            },
            1,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("first contest");
    let error = service
        .create(
            ValidatedCreateContest {
                name: "Official round".into(),
                visibility: ContestVisibility::Private,
                schedule: Some(schedule(30)),
            },
            1,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect_err("overlap must be rejected");
    assert_eq!(error.code(), "COMPETITION_SCHEDULE_OVERLAP");

    service
        .create(
            ValidatedCreateContest {
                name: "Later round".into(),
                visibility: ContestVisibility::Private,
                schedule: Some(schedule(60)),
            },
            1,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("touching half-open intervals do not overlap");
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn clone_copies_configuration_and_optionally_active_teams(pool: PgPool) {
    let actor=sqlx::query_scalar::<_,i64>("INSERT INTO users(username,password_hash,display_name,user_type) VALUES('clone-root','hash','Clone Root','SUPER_ADMIN') RETURNING id").fetch_one(&pool).await.expect("actor");
    let source=sqlx::query_scalar::<_,i64>("INSERT INTO contests(name,status,visibility) VALUES('Clone Source','ENDED','PRIVATE') RETURNING id").fetch_one(&pool).await.expect("source");
    let problem = sqlx::query_scalar::<_, i64>(
        "INSERT INTO problems(slug,title) VALUES('clone-a','Clone A') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("problem");
    sqlx::query("INSERT INTO contest_problems(contest_id,problem_id,alias,display_order,color) VALUES($1,$2,'A',1,'#ff0000')").bind(source).bind(problem).execute(&pool).await.expect("assignment");
    let team = sqlx::query_scalar::<_, i64>(
        "INSERT INTO teams(name,school) VALUES('Clone Team','School') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("team");
    sqlx::query("INSERT INTO contest_teams(contest_id,team_id,participation_type,group_name) VALUES($1,$2,'OFFICIAL','North')").bind(source).bind(team).execute(&pool).await.expect("roster");
    let start = OffsetDateTime::now_utc() + Duration::hours(1);
    let response = ContestService::new(pool.clone())
        .clone_contest(
            source,
            ValidatedContestClone {
                name: "Clone Target".into(),
                visibility: ContestVisibility::Public,
                schedule: Some(ContestSchedule {
                    start_at: start,
                    freeze_at: start + Duration::hours(4),
                    end_at: start + Duration::hours(5),
                }),
                copy_teams: true,
            },
            actor,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("clone");
    assert_eq!(response.source_contest_id, source);
    assert_eq!(response.contest.status, ContestStatus::Draft);
    assert_eq!(response.problems_copied, 1);
    assert_eq!(response.teams_copied, 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT color FROM contest_problems WHERE contest_id=$1")
            .bind(response.contest.id)
            .fetch_one(&pool)
            .await
            .expect("color"),
        "#ff0000"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT group_name FROM contest_teams WHERE contest_id=$1")
            .bind(response.contest.id)
            .fetch_one(&pool)
            .await
            .expect("group"),
        "North"
    );
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn archive_requires_quiescence_and_database_enforces_read_only(pool: PgPool) {
    let actor_id=sqlx::query_scalar::<_,i64>("INSERT INTO users(username,password_hash,display_name,user_type) VALUES('archive-root','hash','Archive Root','SUPER_ADMIN') RETURNING id").fetch_one(&pool).await.expect("actor");
    let contest=sqlx::query_scalar::<_,i64>("INSERT INTO contests(name,status,visibility) VALUES('Archive Contest','ENDED','PRIVATE') RETURNING id").fetch_one(&pool).await.expect("contest");
    let announcement=sqlx::query_scalar::<_,i64>("INSERT INTO announcements(contest_id,title,body,created_by) VALUES($1,'Final','Body',$2) RETURNING id").bind(contest).bind(actor_id).fetch_one(&pool).await.expect("announcement");
    let award_category=sqlx::query_scalar::<_,i64>("INSERT INTO award_categories(contest_id,code,name,display_order) VALUES($1,'CHAMPION','Champion',1) RETURNING id").bind(contest).fetch_one(&pool).await.expect("award category");
    let award_rule=sqlx::query_scalar::<_,i64>("INSERT INTO award_rules(category_id,rule_type,fixed_count) VALUES($1,'FIXED_COUNT',1) RETURNING id").bind(award_category).fetch_one(&pool).await.expect("award rule");
    let run = sqlx::query_scalar::<_, i64>(
        "INSERT INTO resolver_runs(contest_id,official) VALUES($1,true) RETURNING id",
    )
    .bind(contest)
    .fetch_one(&pool)
    .await
    .expect("resolver run");
    let actor = AuthUser {
        id: actor_id,
        username: "archive-root".into(),
        display_name: "Archive Root".into(),
        user_type: UserType::SuperAdmin,
        permissions: vec![],
        password_reset_required: false,
    };
    let service = ContestService::new(pool.clone());
    assert!(
        service
            .transition(
                contest,
                ContestStatus::Archived,
                None,
                &actor,
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            )
            .await
            .is_err()
    );
    sqlx::query("UPDATE resolver_runs SET status='COMPLETED',started_at=now(),completed_at=now() WHERE id=$1")
        .bind(run)
        .execute(&pool)
        .await
        .expect("complete resolver");
    let archived = service
        .transition(contest, ContestStatus::Archived, None, &actor, IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .expect("archive");
    assert_eq!(archived.to, ContestStatus::Archived);
    assert!(
        sqlx::query("UPDATE announcements SET title='Changed' WHERE id=$1")
            .bind(announcement)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(sqlx::query("INSERT INTO announcements(contest_id,title,body,created_by) VALUES($1,'Late','Body',$2)").bind(contest).bind(actor_id).execute(&pool).await.is_err());
    assert!(
        sqlx::query("UPDATE award_rules SET fixed_count=2 WHERE id=$1")
            .bind(award_rule)
            .execute(&pool)
            .await
            .is_err()
    );
}

async fn seed_reopenable_contest(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        r#"
        INSERT INTO contests (name, status, visibility, start_at, freeze_at, end_at)
        VALUES (
            $1, 'ENDED', 'PRIVATE',
            date_trunc('second', now()) - interval '3 hours',
            date_trunc('second', now()) - interval '2 hours',
            date_trunc('second', now()) - interval '1 hour'
        )
        RETURNING id
        "#,
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("seed ended contest")
}

fn user_of_type(id: i64, user_type: UserType) -> AuthUser {
    user_with_permissions(id, user_type, vec![])
}

fn user_with_permissions(id: i64, user_type: UserType, permissions: Vec<String>) -> AuthUser {
    AuthUser {
        id,
        username: format!("user-{id}"),
        display_name: format!("User {id}"),
        user_type,
        permissions,
        password_reset_required: false,
    }
}

fn corrected_end() -> OffsetDateTime {
    // Postgres `timestamptz` keeps microseconds; pre-truncate so the
    // round-tripped value compares exactly.
    let now = OffsetDateTime::now_utc() + Duration::hours(2);
    now.replace_nanosecond(now.nanosecond() / 1_000 * 1_000)
        .expect("microsecond precision is representable")
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn reopen_requires_a_super_admin_and_a_corrected_end_time(pool: PgPool) {
    let service = ContestService::new(pool.clone());
    let contest = seed_reopenable_contest(&pool, "Reopen Contest").await;
    let staff_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('reopen-staff','hash','Staff','STAFF') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("staff");
    // The staff user passes the management gate (permission + assignment), so
    // the reopen policy itself is what refuses them.
    sqlx::query("INSERT INTO contest_management_assignments (user_id, contest_id) VALUES ($1, $2)")
        .bind(staff_id)
        .bind(contest)
        .execute(&pool)
        .await
        .expect("assign contest scope");
    // A staff member with the contest management permission is still refused.
    let staff = user_with_permissions(
        staff_id,
        UserType::Staff,
        vec![crate::features::auth::permissions::CONTEST_MANAGE.to_owned()],
    );
    let error = service
        .transition(
            contest,
            ContestStatus::Running,
            Some(corrected_end()),
            &staff,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect_err("non-super-admin reopen must be refused");
    assert_eq!(error.code(), "CONTEST_REOPEN_FORBIDDEN");

    // A super administrator without a corrected end time is refused too.
    let root = user_of_type(
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('reopen-root','hash','Root','SUPER_ADMIN') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .expect("root"),
        UserType::SuperAdmin,
    );
    let error = service
        .transition(contest, ContestStatus::Running, None, &root, IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .expect_err("reopen without a corrected end time must be refused");
    assert_eq!(error.code(), "VALIDATION_FAILED");

    let corrected = corrected_end();
    let reopened = service
        .transition(
            contest,
            ContestStatus::Running,
            Some(corrected),
            &root,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect("super-admin reopen");
    assert_eq!(reopened.from, ContestStatus::Ended);
    assert_eq!(reopened.to, ContestStatus::Running);
    let (status, end_at): (String, OffsetDateTime) =
        sqlx::query_as("SELECT status, end_at FROM contests WHERE id = $1")
            .bind(contest)
            .fetch_one(&pool)
            .await
            .expect("reload contest");
    assert_eq!(status, "RUNNING");
    assert_eq!(end_at, corrected);
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "requires PostgreSQL"]
async fn reopen_stays_blocked_once_results_are_final(pool: PgPool) {
    let service = ContestService::new(pool.clone());
    let contest = seed_reopenable_contest(&pool, "Reopen Contest").await;
    let root_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO users(username,password_hash,display_name,user_type) VALUES('reopen-root2','hash','Root','SUPER_ADMIN') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("root");
    let root = user_of_type(root_id, UserType::SuperAdmin);
    sqlx::query(
        "INSERT INTO resolver_runs (contest_id, official, status, started_at, completed_at) VALUES ($1, true, 'COMPLETED', now(), now())",
    )
    .bind(contest)
    .execute(&pool)
    .await
    .expect("seed completed resolver run");
    let error = service
        .transition(
            contest,
            ContestStatus::Running,
            Some(corrected_end()),
            &root,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect_err("reopen after the ceremony must be refused");
    assert_eq!(error.code(), "CONTEST_REOPEN_RESOLVER_COMPLETED");

    // Same gate after an explicit scoreboard reveal.
    let contest2 = seed_reopenable_contest(&pool, "Reopen Contest Revealed").await;
    // The reveal-shape CHECK requires the operator to be recorded with the
    // reveal timestamp.
    sqlx::query(
        "UPDATE contests SET scoreboard_revealed_at = now(), scoreboard_revealed_by_user_id = $2 WHERE id = $1",
    )
    .bind(contest2)
    .bind(root_id)
    .execute(&pool)
    .await
    .expect("reveal scoreboard");
    let error = service
        .transition(
            contest2,
            ContestStatus::Running,
            Some(corrected_end()),
            &root,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .await
        .expect_err("reopen after the reveal must be refused");
    assert_eq!(error.code(), "CONTEST_REOPEN_ALREADY_REVEALED");
}
