use std::sync::Arc;

use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rmcp::transport::{
    StreamableHttpServerConfig, StreamableHttpService,
    streamable_http_server::session::never::NeverSessionManager,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use super::{Config, Server, token};

const HOSTS: &str = "127.0.0.1:*,localhost:*,[::1]:*";
const ORIGINS: &str = "http://127.0.0.1:*,http://localhost:*,http://[::1]:*";
const ALLOW_HEADERS: &str = "Authorization, Content-Type, Accept, MCP-Protocol-Version, MCP-Session-Id, Last-Event-ID, Mcp-Method, Mcp-Name";
const EXPOSE_HEADERS: &str = "MCP-Protocol-Version, MCP-Session-Id";

struct Policy {
    hosts: Vec<String>,
    origins: Vec<String>,
    token_digest: [u8; 32],
    stop: CancellationToken,
}

fn patterns(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn allowed(value: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        if let Some(base) = pattern.strip_suffix(":*") {
            // HTTP clients omit a scheme's default port in Host and Origin.
            if value.eq_ignore_ascii_case(base) {
                return true;
            }
            let Some((host, port)) = value.rsplit_once(':') else {
                return false;
            };
            host.eq_ignore_ascii_case(base)
                && port.bytes().all(|c| c.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|n| n != 0)
        } else {
            value.eq_ignore_ascii_case(pattern)
        }
    })
}

fn single(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

impl Policy {
    fn new(cfg: &Config, stop: CancellationToken) -> Result<Self> {
        Ok(Self {
            hosts: patterns(cfg.get("MCP_ALLOWED_HOSTS").unwrap_or(HOSTS)),
            origins: patterns(cfg.get("MCP_ALLOWED_ORIGINS").unwrap_or(ORIGINS)),
            token_digest: Sha256::digest(token(cfg)?).into(),
            stop,
        })
    }

    fn valid_host(&self, req: &Request) -> bool {
        let authority = req.uri().authority().map(|a| a.as_str());
        if req.headers().contains_key(header::HOST) {
            single(req.headers(), header::HOST).is_some_and(|host| {
                authority.is_none_or(|a| a.eq_ignore_ascii_case(host)) && allowed(host, &self.hosts)
            })
        } else {
            // HTTP/2 clients can send :authority without a Host field.
            authority.is_some_and(|a| allowed(a, &self.hosts))
        }
    }

    fn authenticated(&self, headers: &HeaderMap) -> bool {
        let Some((scheme, value)) =
            single(headers, header::AUTHORIZATION).and_then(|v| v.split_once(' '))
        else {
            return false;
        };
        // Compare fixed-width digests so a length mismatch cannot short-circuit.
        scheme.eq_ignore_ascii_case("Bearer")
            && bool::from(self.token_digest.ct_eq(&Sha256::digest(value)))
    }
}

fn failure(status: StatusCode, code: i32, message: &str) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0", "id": null, "error": {"code": code, "message": message}
        })),
    )
        .into_response()
}

fn preflight() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, ALLOW_HEADERS),
            (header::ACCESS_CONTROL_MAX_AGE, "600"),
        ],
    )
        .into_response()
}

async fn guard(State(policy): State<Arc<Policy>>, mut req: Request, next: Next) -> Response {
    let origin = req.headers().get(header::ORIGIN).cloned();
    if origin.is_some() {
        let Some(value) = single(req.headers(), header::ORIGIN) else {
            return failure(
                StatusCode::FORBIDDEN,
                -32003,
                "Forbidden: invalid or duplicate Origin header",
            );
        };
        if !allowed(value, &policy.origins) {
            return failure(
                StatusCode::FORBIDDEN,
                -32003,
                "Forbidden: disallowed Origin header",
            );
        }
    }
    if req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    if !policy.valid_host(&req) {
        return (StatusCode::MISDIRECTED_REQUEST, "Invalid Host header").into_response();
    }
    let mut response = if req.method() == Method::OPTIONS {
        preflight()
    } else if !policy.authenticated(req.headers()) {
        let mut denied = failure(StatusCode::UNAUTHORIZED, -32001, "Unauthorized");
        denied
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        denied
    } else {
        // rmcp makes the HTTP request parts available to handlers.
        req.headers_mut().remove(header::AUTHORIZATION);
        // rmcp's own cancellation takes effect after the body is read.
        // A partially uploaded POST should not keep graceful shutdown open.
        policy
            .stop
            .run_until_cancelled(next.run(req))
            .await
            .unwrap_or_else(|| StatusCode::SERVICE_UNAVAILABLE.into_response())
    };
    let headers = response.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    response
}

pub(super) fn router(server: Arc<Server>, stop: CancellationToken) -> Result<Router> {
    let policy = Arc::new(Policy::new(&server.app.config, stop.clone())?);
    // The guard covers preflight too and validates numeric port wildcards before rmcp.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_cancellation_token(stop)
        .with_allowed_hosts(
            policy
                .hosts
                .iter()
                .map(|s| s.strip_suffix(":*").unwrap_or(s)),
        )
        .with_allowed_origins(policy.origins.clone());
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Ok(Router::new()
        .route_service("/mcp", service)
        .route("/healthz", get(|| async { Json(json!({"ok": true})) }))
        .layer(middleware::from_fn_with_state(policy, guard)))
}
