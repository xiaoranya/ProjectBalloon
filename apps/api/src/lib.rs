/// Interpolates trusted fragments (compile-time `const` column lists, table
/// names) into a SQL string and marks the result audited. Every `$arg` must
/// be a `const`/literal owned by this codebase — never bind a runtime value
/// through this macro: runtime inputs travel as bind parameters. A new call
/// site must name the interpolated fragments in a comment (P3-056).
macro_rules! safe_sql {
    ($($arg:tt)*) => {
        sqlx::AssertSqlSafe(format!($($arg)*))
    };
}

pub mod bootstrap;
pub mod config;
pub mod error;
pub mod features;
mod health;
mod metrics;
pub mod object_storage;
pub mod object_storage_cleanup;
pub mod openapi;
mod pagination;
pub mod state;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, State},
    http::Request,
    middleware,
};

use crate::{
    features::{
        announcements, audit_logs, auth, awards, balloons, clarifications, competition,
        contest_management_scopes, contest_problems, contests, presentation, printing, problems,
        realtime, resolver, scoreboard, scoring, staff_accounts, submissions, teams, training,
        virtual_practice,
    },
    state::AppState,
};
use ipnet::IpNet;
use tracing::Instrument;

async fn request_tracing(
    request: Request<Body>,
    next: middleware::Next,
) -> axum::response::Response {
    let request_id = uuid::Uuid::new_v4();
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    // Load balancers poll these every few seconds; the completion line drops
    // to debug for them so one idle deployment does not drown the log (P3-062).
    let readiness_probe = path == "/livez" || path == "/api/health";
    let span = tracing::info_span!(
        "http_request",
        request_id = %request_id,
        method = %method,
        path = %path,
    );
    let start = std::time::Instant::now();
    // The completion line is logged inside the instrumented future so it
    // carries the span's request_id/method/path fields (P3-062).
    async {
        let response = next.run(request).await;
        let fields = (response.status().as_u16(), start.elapsed().as_millis() as u64);
        if readiness_probe {
            tracing::debug!(status = fields.0, latency_ms = fields.1, "request completed");
        } else {
            tracing::info!(status = fields.0, latency_ms = fields.1, "request completed");
        }
        response
    }
    .instrument(span)
    .await
}

async fn apply_forwarded_client_ip(
    State(trusted_proxy_cidrs): State<Vec<IpNet>>,
    mut request: Request<Body>,
    next: middleware::Next,
) -> axum::response::Response {
    // Never accept a forwarding header from an arbitrary peer. Deployments must
    // explicitly configure the CIDRs in which their reverse proxies run.
    if let Some(peer) = request.extensions().get::<ConnectInfo<std::net::SocketAddr>>().copied()
        && trusted_proxy_cidrs.iter().any(|cidr| cidr.contains(&peer.0.ip()))
        && let Some(value) =
            request.headers().get("x-real-ip").and_then(|value| value.to_str().ok())
        && let Ok(ip) = value.parse::<std::net::IpAddr>()
    {
        request.extensions_mut().insert(ConnectInfo(std::net::SocketAddr::new(ip, peer.0.port())));
    }
    next.run(request).await
}

fn is_daily_only_path(path: &str) -> bool {
    // Prefixes match on segment boundaries: a naive `starts_with` would also
    // swallow sibling routes such as `/api/practice-offseason` (P3-063).
    const DAILY_PREFIXES: [&str; 5] = [
        "/api/public/problem-bank",
        "/api/practice",
        "/api/training",
        "/api/admin/practice",
        "/api/admin/training",
    ];
    let has_prefix = |prefix: &str| {
        path == prefix || (path.starts_with(prefix) && path.as_bytes()[prefix.len()] == b'/')
    };
    path == "/api/auth/register"
        || DAILY_PREFIXES.iter().any(|prefix| has_prefix(prefix))
        || (path.starts_with("/api/admin/problems/")
            && (path.ends_with("/publication") || path.contains("/editorials/")))
}

/// The Swagger UI and its JSON document are development conveniences; a
/// competition deployment must not advertise its API surface to the venue
/// network (P3-051).
fn is_api_docs_path(path: &str) -> bool {
    path == "/api/docs" || path == "/api/openapi.json"
}

async fn enforce_deployment_mode(
    State(state): State<AppState>,
    request: Request<Body>,
    next: middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = request.uri().path();
    if state.deployment_mode().is_competition()
        && (is_daily_only_path(path) || is_api_docs_path(path))
    {
        return crate::error::AppError::not_found(
            "DAILY_FEATURE_DISABLED",
            "This feature is disabled in competition mode",
        )
        .into_response();
    }
    next.run(request).await
}

pub const SERVICE_NAME: &str = "ProjectBalloon";

pub fn router(state: AppState, trusted_proxy_cidrs: Vec<IpNet>) -> Router {
    Router::new()
        .merge(openapi::swagger_ui())
        .merge(health::routes())
        .merge(competition::routes())
        .merge(training::routes())
        .merge(metrics::routes())
        .merge(auth::routes())
        .merge(submissions::routes())
        .merge(virtual_practice::routes())
        .merge(clarifications::routes())
        .merge(announcements::routes())
        .merge(printing::routes())
        .merge(balloons::routes())
        .merge(resolver::routes())
        .merge(awards::routes())
        .merge(presentation::routes())
        .merge(staff_accounts::routes())
        .merge(contest_management_scopes::routes())
        .merge(audit_logs::routes())
        .merge(contests::routes())
        .merge(scoreboard::routes())
        .merge(scoring::routes())
        .merge(contest_problems::routes())
        .merge(problems::routes())
        .merge(teams::routes())
        .merge(realtime::routes())
        .layer(middleware::from_fn_with_state(state.clone(), auth::protect_csrf))
        .layer(middleware::from_fn_with_state(trusted_proxy_cidrs, apply_forwarded_client_ip))
        .layer(middleware::from_fn_with_state(state.clone(), enforce_deployment_mode))
        .layer(middleware::from_fn(request_tracing))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::{is_api_docs_path, is_daily_only_path};

    #[test]
    fn daily_only_paths_cover_the_daily_surface_and_nothing_else() {
        for path in [
            "/api/auth/register",
            "/api/public/problem-bank",
            "/api/public/problem-bank/algorithms",
            "/api/practice",
            "/api/practice/attempts",
            "/api/training/plans",
            "/api/admin/practice/problems",
            "/api/admin/training/plans",
            "/api/admin/problems/7/publication",
            "/api/admin/problems/7/editorials/9",
        ] {
            assert!(is_daily_only_path(path), "{path} must be daily-only");
        }
        for path in [
            "/api/auth/login",
            "/api/auth/register-admin",
            "/api/contests",
            "/api/scoreboard",
            "/api/admin/problems",
            "/api/admin/problems/7",
            "/api/admin/contests/7/publication",
            // Sibling routes sharing a prefix stay reachable (P3-063).
            "/api/practice-offseason",
            "/api/training-plans",
        ] {
            assert!(!is_daily_only_path(path), "{path} must stay available in competition mode");
        }
        for path in ["/api/training", "/api/admin/training/plans/7/sets"] {
            assert!(is_daily_only_path(path), "{path} must remain daily-only");
        }
    }

    #[test]
    fn api_docs_are_exactly_the_swagger_surface() {
        assert!(is_api_docs_path("/api/docs"));
        assert!(is_api_docs_path("/api/openapi.json"));
        // Near misses stay reachable: the docs are disabled verbatim only.
        assert!(!is_api_docs_path("/api/doc"));
        assert!(!is_api_docs_path("/api/openapi.jsonx"));
        assert!(!is_api_docs_path("/api/docs/something"));
    }
}
