use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use project_balloon_api::{
    config::AppConfig,
    features::announcements::AnnouncementScheduleRunner,
    features::auth::LoginRateLimits,
    features::contests::ContestLifecycleRunner,
    features::judge_dispatch::{
        RabbitDeadLetterConsumer, RabbitJudgeResultConsumer, RabbitJudgeTaskPublisher,
        RabbitWorkerHeartbeatConsumer, SubmissionOutboxDispatcher,
        SubmissionOutboxDispatcherConfig, SubmissionStuckReaper,
    },
    features::printing::{CommandLineCupsGateway, CupsDeliveryRunner, CupsGateway},
    features::realtime::{DispatcherConfig, OutboxDispatcher, RealtimePublisher},
    features::redis::RedisHandle,
    features::resolver::ResolverAutoRunner,
    features::scoreboard::ScoreboardCache,
    features::submissions::{BatchRejudgeRunner, ExportTaskRunner, ExportTaskRunnerConfig},
    object_storage::{ObjectStorageHandle, S3ObjectStorage, S3ObjectStorageConfig},
    object_storage_cleanup::{ObjectStorageCleanupConfig, ObjectStorageCleanupRunner},
    router,
    state::AppState,
};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let config = load_config()?;
    project_balloon_api::features::auth::password::warm_up();
    let database = connect_database(&config).await?;
    let redis = connect_redis(&config).await?;
    let object_storage = init_object_storage(&config).await?;
    let cups_gateway = init_cups_gateway(&config);
    let judge_publisher = init_judge_publisher(&config);

    // One shutdown channel drives the graceful server stop, every background
    // runner, and the SSE streams (through AppState), so a single signal ends
    // all of them together.
    let shutdown = watch::Sender::new(false);
    let state = build_app_state(
        &database,
        &config,
        redis.clone(),
        object_storage.clone(),
        cups_gateway.clone(),
        judge_publisher.clone(),
        shutdown.subscribe(),
    )
    .await?;
    let listener = TcpListener::bind(config.bind_address)
        .await
        .context("failed to bind the API listening socket")?;

    let runners = spawn_background_runners(
        &database,
        &config,
        &state,
        object_storage,
        cups_gateway,
        judge_publisher,
        shutdown.clone(),
    )
    .await?;

    // The bound address, not the configured one: an ephemeral port is only
    // known from the socket, and the log must say where the API answers.
    let bound_address =
        listener.local_addr().context("failed to read the bound API listening address")?;
    info!(address = %bound_address, "API listening");

    // The signal watcher raises the shutdown flag *before* `serve` starts
    // draining. SSE handlers only end when they observe the flag, and they
    // keep connections in flight, so a flag sent after `serve().await`
    // returned would deadlock: `serve` waits for the streams, and the streams
    // wait for a flag that is only sent once `serve` returns. It also arms a
    // hard drain deadline so a wedged connection cannot stall shutdown until
    // the orchestrator sends SIGKILL.
    let (signal_seen_tx, signal_seen_rx) = watch::channel(false);
    let shutdown_for_signal = shutdown.clone();
    let signal_watcher = tokio::spawn(async move {
        if let Err(error) = shutdown_signal().await {
            tracing::error!(%error, "signal handler installation failed; exiting");
            std::process::exit(1);
        }
        let _ = shutdown_for_signal.send(true);
        let _ = signal_seen_tx.send(true);
    });
    let mut graceful_rx = signal_seen_rx.clone();
    let mut hard_deadline_rx = signal_seen_rx;
    let serve = axum::serve(
        listener,
        router(state, config.trusted_proxy_cidrs.clone())
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = graceful_rx.wait_for(|seen| *seen).await;
    });
    let server_result = tokio::select! {
        result = serve => result,
        _ = async move {
            let _ = hard_deadline_rx.wait_for(|seen| *seen).await;
            tokio::time::sleep(SERVER_DRAIN_DEADLINE).await;
            warn!(
                deadline_seconds = SERVER_DRAIN_DEADLINE.as_secs(),
                "API server still had in-flight connections after the drain deadline; abandoning them"
            );
        } => Ok(()),
    };
    signal_watcher.abort();

    runners.shutdown(database, server_result).await
}

fn load_config() -> Result<AppConfig> {
    let config = AppConfig::from_env().context("invalid API configuration")?;
    // Timing-equalized verification needs its dummy hashes ready before the
    // first request (P3-002).
    project_balloon_api::features::auth::password::warm_up();
    if config.uses_development_csrf_secret {
        tracing::warn!(
            "using development CSRF secret; set PROJECT_BALLOON_CSRF_SECRET before deployment"
        );
    }
    if !config.secure_cookies {
        tracing::warn!(
            "session and CSRF cookies are not Secure; set PROJECT_BALLOON_SECURE_COOKIES=true for HTTPS deployments"
        );
    }
    Ok(config)
}

/// Bound for establishing the startup PostgreSQL connection. sqlx bounds every
/// pool connection attempt by the acquire timeout, but an outer bound keeps a
/// stalled (as opposed to refused) database from hanging startup entirely.
const DATABASE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Parses the database URL into explicit connect options for the pool.
///
/// sqlx 0.9 does not expose TCP keepalive tuning on `PgConnectOptions` (unlike
/// the MySQL driver), so the operating system defaults govern keepalives; the
/// pool's acquire timeout still bounds every connection establishment.
fn database_connect_options(database_url: &str) -> Result<PgConnectOptions, sqlx::Error> {
    database_url.parse::<PgConnectOptions>()
}

async fn connect_database(config: &AppConfig) -> Result<PgPool> {
    let options = database_connect_options(&config.database_url)
        .context("invalid PostgreSQL connection URL")?;
    let database = tokio::time::timeout(
        DATABASE_CONNECT_TIMEOUT,
        PgPoolOptions::new()
            .max_connections(config.database_max_connections)
            .acquire_timeout(config.database_acquire_timeout)
            // Every connection gets a ceiling on how long one statement may run
            // and how long it may wait for a lock. Without them a single stuck
            // query (or a lock held by a wedged transaction) pins a pool slot
            // forever and the API degrades to `acquire` timeouts everywhere.
            .after_connect(|connection, _meta| {
                Box::pin(async move {
                    sqlx::query("SET statement_timeout = '60s'").execute(&mut *connection).await?;
                    sqlx::query("SET lock_timeout = '15s'").execute(&mut *connection).await?;
                    Ok(())
                })
            })
            .connect_with(options),
    )
    .await
    .context("timed out connecting to PostgreSQL")?
    .context("failed to connect to PostgreSQL")?;

    if config.run_migrations {
        MIGRATOR.run(&database).await.context("failed to run PostgreSQL migrations")?;
        info!("PostgreSQL migrations are current");
    }
    Ok(database)
}

async fn init_object_storage(config: &AppConfig) -> Result<Option<ObjectStorageHandle>> {
    let object_storage = if config.object_storage_enabled {
        Some(ObjectStorageHandle::with_buckets(
            Arc::new(S3ObjectStorage::new(S3ObjectStorageConfig {
                endpoint: config.object_storage_endpoint.clone(),
                region: config.object_storage_region.clone(),
                access_key: config.object_storage_access_key.clone(),
                secret_key: config.object_storage_secret_key.clone(),
                force_path_style: config.object_storage_force_path_style,
                request_timeout: config.object_storage_request_timeout,
                upload_timeout: config.object_storage_upload_timeout,
            })?),
            config.object_storage_problem_bucket.clone(),
            config.object_storage_source_bucket.clone(),
        ))
    } else {
        None
    };
    if let Some(storage) = &object_storage {
        storage
            .assert_buckets_ready()
            .await
            .context("object-storage buckets are missing or unreachable")?;
        info!("object-storage buckets are ready");
    }
    Ok(object_storage)
}

fn init_cups_gateway(config: &AppConfig) -> Option<Arc<dyn CupsGateway>> {
    config.cups_enabled.then(|| {
        Arc::new(CommandLineCupsGateway::new(
            config.cups_printer.clone(),
            config.cups_command_timeout,
        )) as Arc<dyn CupsGateway>
    })
}

fn init_judge_publisher(config: &AppConfig) -> Option<Arc<RabbitJudgeTaskPublisher>> {
    config.rabbitmq_enabled.then(|| {
        RabbitJudgeTaskPublisher::new(config.rabbitmq_url.clone(), config.rabbitmq_request_timeout)
    })
}

/// Redis is required: login sessions, login rate limiting, and the realtime
/// event outbox live exclusively there.
const REDIS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

async fn connect_redis(config: &AppConfig) -> Result<RedisHandle> {
    let handle = tokio::time::timeout(
        REDIS_CONNECT_TIMEOUT,
        RedisHandle::connect_with_pool_size(
            &config.redis_url,
            config.redis_operation_timeout,
            config.redis_pool_size,
        ),
    )
    .await
    .context("timed out connecting to Redis")?
    .context("failed to connect to Redis")?;
    info!(pool_size = handle.pool_size(), "Redis connections established");
    Ok(handle)
}

async fn build_app_state(
    database: &PgPool,
    config: &AppConfig,
    redis: RedisHandle,
    object_storage: Option<ObjectStorageHandle>,
    cups_gateway: Option<Arc<dyn CupsGateway>>,
    judge_publisher: Option<Arc<RabbitJudgeTaskPublisher>>,
    shutdown: watch::Receiver<bool>,
) -> Result<AppState> {
    let login_limits = LoginRateLimits {
        per_ip: config.login_attempt_limit_per_ip,
        per_account: config.login_account_attempt_limit,
    };
    let mut state = match object_storage {
        Some(object_storage) => AppState::with_object_storage(
            database.clone(),
            config.readiness_timeout,
            config.session_ttl,
            config.secure_cookies,
            &config.csrf_secret,
            config.realtime_channel_capacity,
            config.realtime_redis_enabled,
            Some(redis.clone()),
            object_storage,
            login_limits,
        ),
        None => AppState::new(
            database.clone(),
            config.readiness_timeout,
            config.session_ttl,
            config.secure_cookies,
            &config.csrf_secret,
            config.realtime_channel_capacity,
            config.realtime_redis_enabled,
            Some(redis.clone()),
            login_limits,
        ),
    };
    state = state.with_deployment_mode(config.deployment_mode);
    state = state.with_metrics_token(config.metrics_token.clone());
    state = state.with_shutdown(shutdown);
    if config.deployment_mode.is_competition() {
        state.competition().validate_schedule_integrity().await.map_err(|error| {
            anyhow::anyhow!("competition schedule validation failed: {error:?}")
        })?;
    }
    if let Some(publisher) = &judge_publisher {
        state = state.with_judge_publisher(publisher.clone());
    }
    if let Some(gateway) = &cups_gateway {
        state = state.with_cups_gateway(gateway.clone());
    }
    if config.scoreboard_cache_enabled {
        match tokio::time::timeout(
            config.scoreboard_cache_timeout,
            ScoreboardCache::connect(
                &config.redis_url,
                config.scoreboard_cache_ttl,
                config.scoreboard_cache_timeout,
            ),
        )
        .await
        {
            Ok(Ok(cache)) => {
                state = state.with_scoreboard_cache(cache);
                info!(
                    ttl_seconds = config.scoreboard_cache_ttl.as_secs(),
                    "scoreboard Redis cache enabled"
                );
            }
            Ok(Err(error)) => {
                warn!(%error, "scoreboard Redis cache unavailable; continuing with PostgreSQL");
            }
            Err(_) => {
                warn!("scoreboard Redis cache connection timed out; continuing with PostgreSQL")
            }
        }
    }
    Ok(state)
}

/// Spawns a background runner under a supervisor that notices an early exit.
///
/// Runner handles were only ever awaited during shutdown, so a task that
/// panicked mid-run left the process reporting healthy while its work (contest
/// lifecycles, exports, judge dispatch) silently stopped. The supervisor logs
/// the failure the moment it happens and re-raises the panic so shutdown still
/// reports it as a failed task, exactly as before.
fn spawn_supervised<F>(
    name: &'static str,
    shutdown: &watch::Sender<bool>,
    task: F,
) -> JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let observed = shutdown.subscribe();
    let handle = tokio::spawn(task);
    tokio::spawn(async move {
        let outcome = handle.await;
        let stopping = *observed.borrow();
        match outcome {
            Ok(()) => {
                if !stopping {
                    tracing::error!(
                        runner = name,
                        "background runner stopped unexpectedly; its work is no longer running"
                    );
                }
            }
            Err(error) => {
                if !stopping {
                    tracing::error!(
                        runner = name,
                        ?error,
                        "background runner panicked; its work is no longer running"
                    );
                }
                // Keep the shutdown contract: a failed runner must surface as
                // an error rather than being swallowed by the supervisor.
                std::panic::resume_unwind(error.into_panic());
            }
        }
    })
}

/// Every background task spawned by the API plus the channel that stops them.
struct BackgroundRunners {
    shutdown: watch::Sender<bool>,
    dispatcher: Option<JoinHandle<()>>,
    redis_subscriber: Option<JoinHandle<()>>,
    judge_dispatcher: Option<JoinHandle<()>>,
    judge_stuck_reaper: Option<JoinHandle<()>>,
    judge_result_consumer: Option<JoinHandle<()>>,
    worker_heartbeat_consumer: Option<JoinHandle<()>>,
    judge_dead_letter_consumer: Option<JoinHandle<()>>,
    cups_delivery: Option<JoinHandle<()>>,
    object_cleanup: Option<JoinHandle<()>>,
    export: Option<JoinHandle<()>>,
    batch_rejudge: JoinHandle<()>,
    resolver_auto: JoinHandle<()>,
    contest_lifecycle: JoinHandle<()>,
    announcement_schedule: JoinHandle<()>,
}

/// Overall bound for draining the background runners after the shutdown
/// signal. Runners still alive when it expires are logged and aborted so
/// shutdown proceeds (pool close included) instead of hanging until the
/// orchestrator gives up and SIGKILLs the process.
const RUNNER_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(30);

/// Bound for draining in-flight HTTP connections after the shutdown flag is
/// raised. Long-lived SSE streams already end when they observe the flag; this
/// deadline catches wedged transports and clients so `serve` can never keep
/// the process alive past the orchestrator's grace period.
const SERVER_DRAIN_DEADLINE: Duration = Duration::from_secs(10);

impl BackgroundRunners {
    /// Signals every runner, drains them, closes the pool, and applies the
    /// startup/shutdown error precedence of the original single `main`.
    async fn shutdown(self, database: PgPool, server_result: std::io::Result<()>) -> Result<()> {
        self.shutdown_within(database, server_result, RUNNER_SHUTDOWN_DEADLINE).await
    }

    async fn shutdown_within(
        self,
        database: PgPool,
        server_result: std::io::Result<()>,
        deadline: Duration,
    ) -> Result<()> {
        let _sent = self.shutdown.send(true);
        // Named in the order the original sequential shutdown awaited them, so
        // the same failure surfaces first when several runners fail together.
        let mut tasks: Vec<(&'static str, JoinHandle<()>)> = Vec::new();
        if let Some(task) = self.dispatcher {
            tasks.push(("realtime outbox dispatcher", task));
        }
        if let Some(task) = self.redis_subscriber {
            tasks.push(("Redis realtime subscriber", task));
        }
        if let Some(task) = self.judge_dispatcher {
            tasks.push(("submission outbox dispatcher", task));
        }
        if let Some(task) = self.judge_stuck_reaper {
            tasks.push(("stuck-judging reaper", task));
        }
        if let Some(task) = self.judge_result_consumer {
            tasks.push(("Judge result consumer", task));
        }
        if let Some(task) = self.worker_heartbeat_consumer {
            tasks.push(("Worker heartbeat consumer", task));
        }
        if let Some(task) = self.judge_dead_letter_consumer {
            tasks.push(("Judge dead-letter consumer", task));
        }
        if let Some(task) = self.cups_delivery {
            tasks.push(("CUPS delivery runner", task));
        }
        if let Some(task) = self.object_cleanup {
            tasks.push(("object-storage cleanup runner", task));
        }
        if let Some(task) = self.export {
            tasks.push(("submission export runner", task));
        }
        let optional_count = tasks.len();
        tasks.push(("batch rejudge runner", self.batch_rejudge));
        tasks.push(("Resolver auto-play runner", self.resolver_auto));
        tasks.push(("contest lifecycle runner", self.contest_lifecycle));
        tasks.push(("announcement schedule runner", self.announcement_schedule));

        let mut results = join_runners_within_deadline(tasks, deadline).await;
        let required_results = results.split_off(optional_count);

        database.close().await;
        for result in required_results {
            result?;
        }
        server_result.context("API server failed")?;
        for result in results {
            result?;
        }
        Ok(())
    }
}

/// Waits for every runner to finish inside an overall `deadline`; runners
/// still alive when it expires are logged and aborted so shutdown can proceed
/// (pool close included). Returns every runner's outcome in input order — a
/// runner aborted at the deadline reports its cancellation as a failure.
///
/// Each `JoinHandle` is awaited exactly once: the select below holds the
/// handle across the deadline instead of re-awaiting a completed handle.
async fn join_runners_within_deadline(
    tasks: Vec<(&'static str, JoinHandle<()>)>,
    deadline: Duration,
) -> Vec<anyhow::Result<()>> {
    futures_util::future::join_all(tasks.into_iter().map(|(name, mut task)| async move {
        let outcome = tokio::select! {
            result = &mut task => result,
            _ = tokio::time::sleep(deadline) => {
                warn!(runner = name, "background runner did not stop in time; aborting");
                task.abort();
                task.await
            }
        };
        outcome.context(format!("{name} task failed"))
    }))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn spawn_background_runners(
    database: &PgPool,
    config: &AppConfig,
    state: &AppState,
    object_storage: Option<ObjectStorageHandle>,
    cups_gateway: Option<Arc<dyn CupsGateway>>,
    judge_publisher: Option<Arc<RabbitJudgeTaskPublisher>>,
    shutdown: watch::Sender<bool>,
) -> Result<BackgroundRunners> {
    let shutdown_rx = shutdown.subscribe();
    let scoreboard_projection = state.scoreboard_projection();
    let (publisher, redis_subscriber) = if config.realtime_redis_enabled {
        let (publisher, subscriber) = RealtimePublisher::connect_redis(
            &config.redis_url,
            config.realtime_redis_channel.clone(),
            state.realtime().clone(),
            config.realtime_redis_reconnect_delay,
        )
        .await
        .context("failed to initialize Redis realtime fanout")?;
        (publisher, Some(subscriber))
    } else {
        (RealtimePublisher::local(state.realtime().clone()), None)
    };
    let redis_subscriber_task = redis_subscriber.map(|subscriber| {
        spawn_supervised(
            "Redis realtime subscriber",
            &shutdown,
            subscriber.run(shutdown_rx.clone()),
        )
    });
    let dispatcher_task = config
        .realtime_dispatcher_enabled
        .then(|| {
            state.realtime_outbox().cloned().map(|outbox| {
                spawn_supervised(
                    "realtime outbox dispatcher",
                    &shutdown,
                    OutboxDispatcher::new(
                        outbox,
                        publisher,
                        DispatcherConfig {
                            poll_interval: config.realtime_poll_interval,
                            lease: config.realtime_lease,
                            retry_base: config.realtime_retry_base,
                            batch_size: config.realtime_batch_size,
                            max_attempts: config.realtime_max_attempts,
                        },
                    )
                    .run(shutdown_rx.clone()),
                )
            })
        })
        .flatten();
    let judge_dispatcher_task = judge_publisher.as_ref().map(|publisher| {
        spawn_supervised(
            "submission outbox dispatcher",
            &shutdown,
            SubmissionOutboxDispatcher::new(
                database.clone(),
                publisher.clone(),
                SubmissionOutboxDispatcherConfig {
                    poll_interval: config.judge_dispatch_poll_interval,
                    lease: config.judge_dispatch_lease,
                    retry_base: config.judge_dispatch_retry_base,
                    batch_size: config.judge_dispatch_batch_size,
                    max_attempts: config.judge_dispatch_max_attempts,
                },
            )
            .with_outbox_option(state.realtime_outbox().cloned())
            .run(shutdown_rx.clone()),
        )
    });
    // The reaper only makes sense when judge dispatch runs: without a
    // publisher a requeued row could never be sent again.
    let judge_stuck_reaper_task = judge_publisher.as_ref().map(|_| {
        spawn_supervised(
            "stuck-judging reaper",
            &shutdown,
            SubmissionStuckReaper::new(
                database.clone(),
                config.judge_stuck_requeue_interval,
                config.judge_dispatch_max_attempts,
            )
            .run(shutdown_rx.clone()),
        )
    });
    let batch_rejudge_task = spawn_supervised(
        "batch rejudge runner",
        &shutdown,
        BatchRejudgeRunner::new(database.clone()).run(shutdown_rx.clone()),
    );
    let cleanup_storage = object_storage.clone();
    let delivery_storage = object_storage.clone();
    let export_task = object_storage.map(|storage| {
        spawn_supervised(
            "submission export runner",
            &shutdown,
            ExportTaskRunner::new(
                database.clone(),
                storage,
                ExportTaskRunnerConfig {
                    poll_interval: Duration::from_secs(2),
                    lease: Duration::from_secs(600),
                    retry_base: Duration::from_secs(5),
                    output_ttl: Duration::from_secs(86_400),
                },
            )
            .run(shutdown_rx.clone()),
        )
    });
    let resolver_auto_task = spawn_supervised(
        "Resolver auto-play runner",
        &shutdown,
        ResolverAutoRunner::new(database.clone())
            .with_outbox_option(state.realtime_outbox().cloned())
            .run(shutdown_rx.clone()),
    );
    let contest_lifecycle_task = spawn_supervised(
        "contest lifecycle runner",
        &shutdown,
        ContestLifecycleRunner::new(database.clone())
            .with_outbox_option(state.realtime_outbox().cloned())
            .with_projection_option(scoreboard_projection.clone())
            .run(shutdown_rx.clone()),
    );
    let announcement_schedule_task = spawn_supervised(
        "announcement schedule runner",
        &shutdown,
        AnnouncementScheduleRunner::new(database.clone())
            .with_outbox_option(state.realtime_outbox().cloned())
            .run(shutdown_rx.clone()),
    );
    let judge_result_consumer_task = config.rabbitmq_enabled.then(|| {
        spawn_supervised(
            "Judge result consumer",
            &shutdown,
            RabbitJudgeResultConsumer::new(
                database.clone(),
                config.rabbitmq_url.clone(),
                config.rabbitmq_request_timeout,
                config.judge_result_reconnect_delay,
                config.judge_result_prefetch,
            )
            .with_outbox_option(state.realtime_outbox().cloned())
            .with_projection_option(scoreboard_projection.clone())
            .run(shutdown_rx.clone()),
        )
    });
    let worker_heartbeat_consumer_task = config.rabbitmq_enabled.then(|| {
        spawn_supervised(
            "Worker heartbeat consumer",
            &shutdown,
            RabbitWorkerHeartbeatConsumer::new(
                database.clone(),
                config.rabbitmq_url.clone(),
                config.rabbitmq_request_timeout,
                config.judge_result_reconnect_delay,
                config.judge_result_prefetch,
            )
            .run(shutdown_rx.clone()),
        )
    });
    let judge_dead_letter_consumer_task = config.rabbitmq_enabled.then(|| {
        spawn_supervised(
            "Judge dead-letter consumer",
            &shutdown,
            RabbitDeadLetterConsumer::new(
                database.clone(),
                config.rabbitmq_url.clone(),
                config.rabbitmq_request_timeout,
                config.judge_result_reconnect_delay,
                config.judge_result_prefetch,
            )
            .with_outbox_option(state.realtime_outbox().cloned())
            .run(shutdown_rx.clone()),
        )
    });
    let cups_delivery_task = match (cups_gateway, delivery_storage) {
        (Some(gateway), Some(storage)) => Some(spawn_supervised(
            "CUPS delivery runner",
            &shutdown,
            CupsDeliveryRunner::new(database.clone(), storage, gateway)
                .with_outbox_option(state.realtime_outbox().cloned())
                .run(shutdown_rx.clone()),
        )),
        (Some(_), None) => {
            warn!("CUPS delivery enabled without object storage; delivery runner is disabled");
            None
        }
        (None, _) => None,
    };
    let object_cleanup_task = cleanup_storage.map(|storage| {
        spawn_supervised(
            "object-storage cleanup runner",
            &shutdown,
            ObjectStorageCleanupRunner::new(
                database.clone(),
                storage,
                ObjectStorageCleanupConfig {
                    poll_interval: config.object_cleanup_poll_interval,
                    lease: config.object_cleanup_lease,
                    retry_base: config.object_cleanup_retry_base,
                    batch_size: config.object_cleanup_batch_size,
                },
            )
            .run(shutdown_rx.clone()),
        )
    });

    Ok(BackgroundRunners {
        shutdown,
        dispatcher: dispatcher_task,
        redis_subscriber: redis_subscriber_task,
        judge_dispatcher: judge_dispatcher_task,
        judge_stuck_reaper: judge_stuck_reaper_task,
        judge_result_consumer: judge_result_consumer_task,
        worker_heartbeat_consumer: worker_heartbeat_consumer_task,
        judge_dead_letter_consumer: judge_dead_letter_consumer_task,
        cups_delivery: cups_delivery_task,
        object_cleanup: object_cleanup_task,
        export: export_task,
        batch_rejudge: batch_rejudge_task,
        resolver_auto: resolver_auto_task,
        contest_lifecycle: contest_lifecycle_task,
        announcement_schedule: announcement_schedule_task,
    })
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("project_balloon_api=info"));
    tracing_subscriber::fmt().with_env_filter(filter).json().init();
}

async fn shutdown_signal() -> Result<(), std::io::Error> {
    // Both handlers are installed before anything is awaited, and an
    // installation failure is a startup error: a process that cannot install
    // its signal handlers would only ever stop via SIGKILL — no graceful drain,
    // no checkpoint — so exit instead of running ungracefully (P3-050).
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut terminate = signal(SignalKind::terminate())?;
        // Either signal ends the wait on its own: orchestrators stop the API
        // with SIGTERM and operators with Ctrl-C, never both. Awaiting one
        // after the other left a lone SIGINT hanging and a lone SIGTERM
        // killing the process outright.
        tokio::select! {
            result = ctrl_c => result?,
            _ = terminate.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await?;
    }

    info!("API shutdown requested");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pool() -> PgPool {
        PgPoolOptions::new().connect_lazy_with(
            database_connect_options("postgres://127.0.0.1:5432/project-balloon-shutdown-test")
                .expect("database URL must parse"),
        )
    }

    #[test]
    fn database_connect_options_parse_the_database_url() {
        let options =
            database_connect_options("postgres://balloon:secret@db.internal:5433/contest")
                .expect("a valid database URL");
        assert_eq!(options.get_host(), "db.internal");
        assert_eq!(options.get_port(), 5433);
        assert_eq!(options.get_database(), Some("contest"));
        assert_eq!(options.get_username(), "balloon");
        assert!(database_connect_options("::not a url::").is_err());
    }

    #[tokio::test]
    async fn shutdown_joins_finished_runners_and_reports_clean_exit() {
        let runners = BackgroundRunners {
            shutdown: watch::Sender::new(false),
            dispatcher: Some(tokio::spawn(async {})),
            redis_subscriber: None,
            judge_dispatcher: Some(tokio::spawn(async {})),
            judge_stuck_reaper: None,
            judge_result_consumer: None,
            worker_heartbeat_consumer: None,
            judge_dead_letter_consumer: None,
            cups_delivery: None,
            object_cleanup: None,
            export: None,
            batch_rejudge: tokio::spawn(async {}),
            resolver_auto: tokio::spawn(async {}),
            contest_lifecycle: tokio::spawn(async {}),
            announcement_schedule: tokio::spawn(async {}),
        };
        runners
            .shutdown_within(test_pool(), Ok(()), Duration::from_secs(5))
            .await
            .expect("every runner stopped, so shutdown must succeed");
    }

    #[tokio::test]
    async fn shutdown_aborts_runners_that_outlive_the_deadline() {
        let runners = BackgroundRunners {
            shutdown: watch::Sender::new(false),
            dispatcher: None,
            redis_subscriber: None,
            judge_dispatcher: None,
            judge_stuck_reaper: None,
            judge_result_consumer: None,
            worker_heartbeat_consumer: None,
            judge_dead_letter_consumer: None,
            cups_delivery: None,
            object_cleanup: None,
            export: None,
            batch_rejudge: tokio::spawn(async {}),
            resolver_auto: tokio::spawn(std::future::pending::<()>()),
            contest_lifecycle: tokio::spawn(std::future::pending::<()>()),
            announcement_schedule: tokio::spawn(async {}),
        };
        let error = runners
            .shutdown_within(test_pool(), Ok(()), Duration::from_millis(50))
            .await
            .expect_err("runners that ignore shutdown must fail the shutdown");
        assert!(
            error.to_string().contains("Resolver auto-play runner task failed"),
            "unexpected error: {error:#}"
        );
    }
}
