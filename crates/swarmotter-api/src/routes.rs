// SPDX-License-Identifier: Apache-2.0

//! API route definitions and the assembled router.

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, Request, StatusCode},
    middleware::{from_fn, from_fn_with_state, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Extension, Router,
};
use serde::Deserialize;
use swarmotter_core::config::{normalize_trusted_host, Config};
use swarmotter_core::hash::TorrentKey;

use crate::state::SharedState;
use crate::{envelope, handlers};

const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Router-selected request limit for handlers that stream bodies instead of
/// using Axum's eager byte extractor.
#[derive(Debug, Clone, Copy)]
pub struct ConfiguredRequestBodyLimit(pub usize);

/// Build the full API router, mounted under `/api/v1`.
pub fn app_router(state: SharedState) -> Router {
    app_router_with_body_limit(state, DEFAULT_MAX_REQUEST_BODY_BYTES)
}

/// Build the full API router with an explicit request body limit.
pub fn app_router_with_body_limit(state: SharedState, max_request_body_bytes: usize) -> Router {
    let v1 = api_v1_router(state.clone(), max_request_body_bytes);
    let transmission = Router::new()
        .route(
            "/transmission/rpc",
            get(handlers::transmission::negotiate_session).post(handlers::transmission::rpc),
        )
        .layer(DefaultBodyLimit::max(max_request_body_bytes));
    let qbittorrent = Router::new()
        .route("/api/v2/auth/login", post(handlers::qbittorrent::login))
        .route("/api/v2/auth/logout", post(handlers::qbittorrent::logout))
        .route("/api/v2/app/version", get(handlers::qbittorrent::version))
        .route(
            "/api/v2/app/webapiVersion",
            get(handlers::qbittorrent::webapi_version),
        )
        .route(
            "/api/v2/torrents/info",
            get(handlers::qbittorrent::torrents_info),
        )
        .route(
            "/api/v2/torrents/categories",
            get(handlers::qbittorrent::torrents_categories),
        )
        .route(
            "/api/v2/torrents/add",
            post(handlers::qbittorrent::torrents_add),
        )
        .route(
            "/api/v2/torrents/delete",
            post(handlers::qbittorrent::torrents_delete),
        )
        .route(
            "/api/v2/torrents/pause",
            post(handlers::qbittorrent::torrents_pause),
        )
        .route(
            "/api/v2/torrents/resume",
            post(handlers::qbittorrent::torrents_resume),
        )
        .route(
            "/api/v2/torrents/stop",
            post(handlers::qbittorrent::torrents_pause),
        )
        .route(
            "/api/v2/torrents/start",
            post(handlers::qbittorrent::torrents_resume),
        )
        .route(
            "/api/v2/torrents/setCategory",
            post(handlers::qbittorrent::torrents_set_category),
        )
        .route(
            "/api/v2/torrents/recheck",
            post(handlers::qbittorrent::torrents_recheck),
        )
        .route(
            "/api/v2/torrents/reannounce",
            post(handlers::qbittorrent::torrents_reannounce),
        )
        .route(
            "/api/v2/torrents/setLocation",
            post(handlers::qbittorrent::torrents_set_location),
        )
        .route(
            "/api/v2/torrents/renameFile",
            post(handlers::qbittorrent::torrents_rename_file),
        )
        .route(
            "/api/v2/torrents/properties",
            get(handlers::qbittorrent::torrents_properties),
        )
        .route(
            "/api/v2/torrents/trackers",
            get(handlers::qbittorrent::torrents_trackers),
        )
        .route(
            "/api/v2/torrents/files",
            get(handlers::qbittorrent::torrents_files),
        )
        .layer(DefaultBodyLimit::max(max_request_body_bytes));

    // Router layers are applied inside-out: adding the guard after all control
    // surfaces makes it the single outermost layer. It therefore rejects an
    // unsafe browser request before native auth, Transmission auth/session
    // negotiation, qBittorrent auth, compatibility-enabled checks, body
    // extraction, or any mutation. The injected state is consulted only for a
    // syntactically valid Chrome extension origin, which must authenticate at
    // this outer boundary. See ADR-0044/ADR-0049.
    let controls = Router::new()
        .merge(transmission)
        .merge(qbittorrent)
        .nest("/api/v1", v1)
        .layer(from_fn_with_state(state.clone(), browser_origin_guard));

    Router::new()
        // Public, version-matched API documentation. Operations still use the
        // normal same-origin API authentication when executed.
        .route("/api/docs", get(handlers::docs::docs_page))
        .route("/api/openapi.json", get(handlers::docs::openapi_json))
        // Public health route that neither mutates nor reveals torrent data.
        .route("/health", get(handlers::health::root_health))
        .route("/live", get(handlers::health::live))
        .merge(controls)
        .with_state(state)
}

fn api_v1_router(state: SharedState, max_request_body_bytes: usize) -> Router<SharedState> {
    Router::new()
        // Health & version
        .route("/health", get(handlers::health::health))
        .route("/version", get(handlers::health::version))
        // Stats
        .route("/stats", get(handlers::stats::global_stats))
        // Storage
        .route("/storage/roots", get(handlers::storage::storage_roots))
        // Autopilot
        .route("/autopilot/status", get(handlers::autopilot::status))
        // Policy profiles and explainable inheritance
        .route(
            "/profiles",
            get(handlers::policies::list_profiles).put(handlers::policies::replace_profiles),
        )
        // Global peer-admission policy and its compiled/audit status.
        .route(
            "/peer-filter",
            get(handlers::peer_filter::status).put(handlers::peer_filter::replace),
        )
        .route(
            "/peer-filter/unban",
            post(handlers::peer_filter::unban_global),
        )
        // Torrent management
        .route("/torrents", get(handlers::torrents::list_torrents))
        .route(
            "/torrents",
            post(handlers::torrents::add_torrent_file_or_magnet),
        )
        .route("/torrents/query", get(handlers::torrents::query_torrents))
        .route("/torrents/magnet", post(handlers::torrents::add_magnet))
        .route("/torrents/file", post(handlers::torrents::add_torrent_file))
        .route("/torrents/bulk", post(handlers::torrents::add_torrents))
        .route("/torrents/create", post(handlers::creation::create_torrent))
        .route(
            "/torrents/create/roots",
            get(handlers::creation::creation_roots),
        )
        .route(
            "/torrents/remove",
            post(handlers::torrents::remove_torrents),
        )
        .route("/torrents/bulk/pause", post(handlers::torrents::bulk_pause))
        .route(
            "/torrents/bulk/resume",
            post(handlers::torrents::bulk_resume),
        )
        .route(
            "/torrents/bulk/recheck",
            post(handlers::torrents::bulk_recheck),
        )
        .route(
            "/torrents/bulk/restart",
            post(handlers::torrents::bulk_restart),
        )
        .route(
            "/torrents/{hash}/metainfo",
            get(handlers::torrents::export_metainfo),
        )
        .route(
            "/torrents/{hash}/magnet",
            get(handlers::torrents::get_magnet),
        )
        .route(
            "/torrents/{hash}/annotation",
            put(handlers::torrents::set_annotation),
        )
        .route("/torrents/export", post(handlers::torrents::export_archive))
        .route(
            "/torrents/{hash}",
            get(handlers::torrents::get_torrent).delete(handlers::torrents::remove_torrent),
        )
        .route(
            "/torrents/{hash}/stats",
            get(handlers::stats::torrent_stats),
        )
        .route(
            "/torrents/{hash}/policy",
            get(handlers::policies::torrent_policy).put(handlers::policies::set_torrent_profile),
        )
        .route(
            "/torrents/{hash}/storage-preview",
            post(handlers::policies::storage_path_preview),
        )
        .route(
            "/torrents/{hash}/encryption-mode",
            put(handlers::policies::set_torrent_encryption_mode),
        )
        .route(
            "/torrents/{hash}/autopilot",
            get(handlers::autopilot::get_torrent_autopilot)
                .post(handlers::autopilot::set_torrent_autopilot),
        )
        .route("/torrents/{hash}/pause", post(handlers::torrents::pause))
        .route("/torrents/{hash}/resume", post(handlers::torrents::resume))
        .route(
            "/torrents/{hash}/start",
            post(handlers::torrents::start_now),
        )
        .route("/torrents/{hash}/stop", post(handlers::torrents::stop))
        .route(
            "/torrents/{hash}/recheck",
            post(handlers::torrents::recheck),
        )
        .route(
            "/torrents/{hash}/reannounce",
            post(handlers::torrents::reannounce),
        )
        .route("/torrents/{hash}/move", post(handlers::torrents::move_data))
        .route(
            "/torrents/{hash}/labels",
            post(handlers::torrents::set_labels),
        )
        .route(
            "/torrents/{hash}/limits",
            post(handlers::torrents::set_limits),
        )
        .route(
            "/torrents/{hash}/seeding",
            put(handlers::torrents::set_seeding),
        )
        .route(
            "/torrents/{hash}/files",
            get(handlers::files::list_files).patch(handlers::files::patch_files),
        )
        .route(
            "/torrents/{hash}/files/wanted",
            post(handlers::files::set_wanted),
        )
        .route(
            "/torrents/{hash}/files/priority",
            post(handlers::files::set_priority),
        )
        .route(
            "/torrents/{hash}/files/{index}/rename",
            post(handlers::files::rename_path),
        )
        .route(
            "/torrents/{hash}/trackers",
            get(handlers::trackers::list_trackers).post(handlers::trackers::add_tracker),
        )
        .route(
            "/torrents/{hash}/trackers/retry",
            post(handlers::trackers::retry_tracker),
        )
        .route(
            "/torrents/{hash}/trackers/policy",
            post(handlers::trackers::set_tracker_policy),
        )
        .route(
            "/torrents/{hash}/trackers/cleanup/preview",
            post(handlers::trackers::cleanup_trackers_preview),
        )
        .route(
            "/torrents/{hash}/trackers/cleanup",
            post(handlers::trackers::cleanup_trackers),
        )
        .route(
            "/torrents/{hash}/trackers/diagnostics",
            get(handlers::trackers::tracker_diagnostics),
        )
        .route(
            "/torrents/{hash}/webseeds",
            get(handlers::trackers::list_webseeds),
        )
        .route(
            "/torrents/{hash}/trackers/{url}",
            axum::routing::delete(handlers::trackers::remove_tracker),
        )
        .route(
            "/torrents/{hash}/trackers/edit",
            post(handlers::trackers::edit_tracker),
        )
        .route("/torrents/{hash}/peers", get(handlers::peers::list_peers))
        .route(
            "/torrents/{hash}/peers/ban",
            post(handlers::peer_filter::ban),
        )
        .route(
            "/torrents/{hash}/peers/unban",
            post(handlers::peer_filter::unban),
        )
        .route(
            "/torrents/{hash}/queue/move-up",
            post(handlers::queue::move_up),
        )
        .route(
            "/torrents/{hash}/queue/move-down",
            post(handlers::queue::move_down),
        )
        .route(
            "/torrents/{hash}/queue/move-top",
            post(handlers::queue::move_top),
        )
        .route(
            "/torrents/{hash}/queue/move-bottom",
            post(handlers::queue::move_bottom),
        )
        // Master session traffic switch
        .route(
            "/session",
            get(handlers::session::get_session).put(handlers::session::set_session),
        )
        // Settings
        .route(
            "/settings",
            get(handlers::settings::get_settings)
                .patch(handlers::settings::update_settings)
                .put(handlers::settings::replace_settings),
        )
        // Network
        .route("/network/health", get(handlers::network::network_health))
        .route(
            "/network/port-mapping",
            get(handlers::network::port_mapping_status),
        )
        .route(
            "/network/port-mapping/refresh",
            post(handlers::network::refresh_port_mapping),
        )
        .route("/network/port-test", post(handlers::network::port_test))
        .route(
            "/network/diagnostics",
            get(handlers::diagnostics::network_diagnostics),
        )
        // Local trash, cleanup preview, restore, and retention rules
        .route("/trash", get(handlers::trash::status))
        .route("/trash/preview", post(handlers::trash::preview))
        .route("/trash/apply", post(handlers::trash::apply))
        .route("/trash/{id}/restore", post(handlers::trash::restore))
        .route("/trash/{id}", axum::routing::delete(handlers::trash::purge))
        // RSS subscriptions and durable history
        .route(
            "/rss",
            get(handlers::rss::list_subscriptions).post(handlers::rss::create_subscription),
        )
        .route(
            "/rss/{id}",
            put(handlers::rss::update_subscription).delete(handlers::rss::delete_subscription),
        )
        .route(
            "/rss/preview",
            post(handlers::rss::preview_draft_subscription),
        )
        .route(
            "/rss/{id}/preview",
            get(handlers::rss::preview_subscription),
        )
        .route("/rss/{id}/poll", post(handlers::rss::poll_subscription))
        .route("/rss/{id}/retry", post(handlers::rss::retry_subscription))
        .route("/rss/{id}/decisions", get(handlers::rss::decisions))
        .route(
            "/rss/history/completions",
            axum::routing::delete(handlers::rss::clear_completions),
        )
        .route("/rss/diagnostics", get(handlers::rss::diagnostics))
        // Watch folders
        .route("/watch/scan", post(handlers::watch::watch_scan))
        .route("/watch/history", get(handlers::watch::watch_history))
        .route("/watch/status", get(handlers::diagnostics::watch_status))
        // Logs and health checks.
        .route("/logs/recent", get(handlers::diagnostics::recent_logs))
        .route("/doctor", get(handlers::diagnostics::doctor_report))
        .route("/reset", post(handlers::diagnostics::reset_downloads))
        // Events (SSE)
        .route("/events", get(handlers::events::sse_events))
        // WebSocket
        .route("/ws", get(handlers::events::ws_handler))
        .layer(DefaultBodyLimit::max(max_request_body_bytes))
        .layer(Extension(ConfiguredRequestBodyLimit(
            max_request_body_bytes,
        )))
        .layer(from_fn_with_state(state.clone(), require_api_auth))
        .layer(from_fn(native_rejection_envelope))
        .with_state(state)
}

/// Axum's built-in JSON/query extractors answer with plain text and one of
/// 400/413/415/422. The native API contract promises the standard envelope for
/// every response, so translate only those rejection responses without
/// touching handler-produced envelopes or compatibility text surfaces.
async fn native_rejection_envelope(req: Request<Body>, next: Next) -> Response {
    let response = next.run(req).await;
    let status = response.status();
    if !matches!(
        status,
        StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::UNSUPPORTED_MEDIA_TYPE
            | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return response;
    }
    let is_text = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/plain"));
    if !is_text {
        return response;
    }
    let (_, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .unwrap_or_default();
    let message = String::from_utf8_lossy(&bytes);
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        envelope::error_to_json("invalid_request", message.trim()),
    )
        .into_response()
}

/// Shared browser-origin guard applied to every control route (`/api/v1`,
/// `/transmission/rpc`, `/api/v2`) before surface authentication/session checks
/// and compatibility-enabled checks. Same-origin and headerless requests retain
/// their normal behavior. A valid `chrome-extension://` origin is deliberately
/// cross-origin and may continue only when API authentication is enabled and
/// the request presents the configured API token at this outer boundary.
/// See ADR-0044/ADR-0049 (Phase 3).
pub async fn browser_origin_guard(
    State(state): State<SharedState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    match classify_browser_request(&req) {
        Ok(BrowserRequestKind::SameOriginOrAutomation) => {
            let cfg = state.daemon.get_config().await;
            if !cfg.api.require_auth {
                if let Err((code, message)) = classify_unauthenticated_host(&cfg, &req) {
                    return browser_security_error(&req, code, message);
                }
            }
            drop(cfg);
            next.run(req).await
        }
        Ok(BrowserRequestKind::ChromeExtension) => {
            let cfg = state.daemon.get_config().await;
            let authenticated = cfg.api.require_auth
                && cfg
                    .api
                    .auth_token
                    .as_deref()
                    .is_some_and(|expected| extension_request_has_token(&req, expected));
            if authenticated {
                next.run(req).await
            } else {
                browser_security_error(
                    &req,
                    "extension_origin_forbidden",
                    "Chrome extension API access requires api.require_auth = true and a valid configured API token",
                )
            }
        }
        Err((code, message)) => browser_security_error(&req, code, message),
    }
}

/// For an unauthenticated control plane, reject an attacker-controlled
/// hostname that resolves to this listener. Same-origin Origin/Host equality
/// alone does not stop DNS rebinding; loopback names, IP literals, and
/// explicitly configured trusted hosts are accepted.
fn classify_unauthenticated_host(
    config: &Config,
    req: &Request<Body>,
) -> std::result::Result<(), (&'static str, &'static str)> {
    // Automation clients need not send browser metadata. Host validation is
    // required only for browser-shaped requests; a browser always supplies a
    // Host and either Origin or Fetch Metadata, so this still closes rebinding.
    let browser_shaped =
        req.headers().contains_key(header::ORIGIN) || req.headers().contains_key("sec-fetch-site");
    if !browser_shaped {
        return Ok(());
    }
    let host = match single_header(req.headers(), header::HOST.as_str()) {
        Ok(Some(host)) => host,
        Ok(None) | Err(()) => {
            return Err((
                "untrusted_host",
                "Host must be one valid authority while API authentication is disabled",
            ))
        }
    };
    let authority = host
        .parse::<axum::http::uri::Authority>()
        .ok()
        .filter(|authority| !authority.as_str().contains('@'))
        .ok_or(("untrusted_host", "Host must be one valid authority"))?;
    let Some(hostname) = normalize_trusted_host(authority.as_str()) else {
        return Err(("untrusted_host", "Host must be one valid hostname or IP"));
    };
    let ip_literal = hostname.parse::<std::net::IpAddr>().is_ok();
    let loopback = hostname == "localhost"
        || hostname
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let trusted = config
        .api
        .trusted_hosts
        .iter()
        .filter_map(|candidate| normalize_trusted_host(candidate))
        .any(|candidate| candidate == hostname);
    if ip_literal || loopback || trusted {
        Ok(())
    } else {
        Err((
            "untrusted_host",
            "Host is not allowed by this unauthenticated configuration; use a loopback/IP Host or add it to api.trusted_hosts",
        ))
    }
}

async fn require_api_auth(
    State(state): State<SharedState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let cfg = state.daemon.get_config().await;
    if !cfg.api.require_auth {
        return next.run(req).await;
    }
    let Some(expected) = cfg.api.auth_token.as_deref() else {
        return auth_error(
            StatusCode::UNAUTHORIZED,
            "api authentication is not configured",
        );
    };
    if request_has_token(&req, expected) {
        return next.run(req).await;
    }
    auth_error(StatusCode::UNAUTHORIZED, "missing or invalid API token")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrowserRequestKind {
    SameOriginOrAutomation,
    ChromeExtension,
}

fn classify_browser_request(
    req: &Request<Body>,
) -> Result<BrowserRequestKind, (&'static str, &'static str)> {
    let headers = req.headers();
    let origin = match single_header(headers, header::ORIGIN.as_str()) {
        Ok(origin) => origin,
        Err(()) => {
            return Err((
                "cross_origin_forbidden",
                "Origin must be one valid UTF-8 header value",
            ));
        }
    };
    let fetch_site = match single_header(headers, "sec-fetch-site") {
        Ok(fetch_site) => fetch_site,
        Err(()) => {
            return Err((
                "cross_origin_forbidden",
                "Sec-Fetch-Site must be one valid UTF-8 header value",
            ));
        }
    };

    // Fetch Metadata is an allowlist. Unknown, malformed, and differently
    // cased values are rejected rather than treated as non-browser traffic.
    if !matches!(fetch_site, None | Some("same-origin") | Some("none")) {
        return Err((
            "cross_origin_forbidden",
            "cross-origin browser requests are not allowed",
        ));
    }

    if let Some(origin) = origin {
        // A serialized origin is exactly `scheme://authority`. It cannot carry
        // a list separator, whitespace, user information, a path, a query, or
        // a fragment. The scheme is deliberately not compared with the request
        // because TLS-terminating reverse proxies are supported by ADR-0044.
        if origin.eq_ignore_ascii_case("null") {
            return Err((
                "cross_origin_forbidden",
                "opaque browser Origin is not allowed",
            ));
        }
        if origin.contains(',') || origin.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(("cross_origin_forbidden", "malformed browser Origin header"));
        }
        let Some(parsed) = origin.parse::<axum::http::Uri>().ok() else {
            return Err(("cross_origin_forbidden", "malformed browser Origin header"));
        };
        let origin_authority = parsed.authority();
        // `http::Uri` normalizes an authority-only absolute URI to path `/`, so
        // compare the serialized suffix rather than `path_and_query()` to tell
        // `scheme://authority` from an Origin that actually supplied a suffix.
        let authority_only = origin_authority.is_some_and(|authority| {
            origin
                .find("://")
                .and_then(|separator| origin.get(separator + 3..))
                == Some(authority.as_str())
        });
        if parsed.scheme().is_none()
            || origin_authority.is_none()
            || !authority_only
            || origin_authority.is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Err(("cross_origin_forbidden", "malformed browser Origin header"));
        }

        let request_authority = match single_header(headers, header::HOST.as_str()) {
            Ok(Some(host)) => host
                .parse::<axum::http::uri::Authority>()
                .ok()
                .filter(|authority| !authority.as_str().contains('@')),
            Ok(None) | Err(()) => None,
        };
        let Some(request_authority) = request_authority else {
            return Err((
                "cross_origin_forbidden",
                "Host must be one valid authority header value",
            ));
        };

        if parsed.scheme_str() == Some("chrome-extension") {
            let Some(authority) = origin_authority else {
                return Err(("cross_origin_forbidden", "malformed browser Origin header"));
            };
            let extension_id = authority.host();
            let valid_extension_id = authority.port_u16().is_none()
                && extension_id.len() == 32
                && extension_id.bytes().all(|byte| matches!(byte, b'a'..=b'p'));
            if !valid_extension_id {
                return Err((
                    "cross_origin_forbidden",
                    "malformed Chrome extension Origin",
                ));
            }
            return Ok(BrowserRequestKind::ChromeExtension);
        }
        let same_authority =
            origin_authority.is_some_and(|origin| authority_matches(origin, &request_authority));
        if !same_authority {
            return Err((
                "cross_origin_forbidden",
                "browser Origin must match the request Host",
            ));
        }
    }

    Ok(BrowserRequestKind::SameOriginOrAutomation)
}

/// Read an origin-policy header without HeaderMap's first-value collapsing.
/// Duplicate field lines and non-UTF-8 values are ambiguous and fail closed.
fn single_header<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    value.to_str().map(Some).map_err(|_| ())
}

fn authority_matches(
    left: &axum::http::uri::Authority,
    right: &axum::http::uri::Authority,
) -> bool {
    left.host()
        .trim_end_matches('.')
        .eq_ignore_ascii_case(right.host().trim_end_matches('.'))
        && left.port_u16() == right.port_u16()
}

pub(crate) fn request_has_token(req: &Request<Body>, expected: &str) -> bool {
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let direct = req
        .headers()
        .get("x-swarmotter-auth")
        .and_then(|v| v.to_str().ok());
    bearer
        .into_iter()
        .chain(direct)
        .any(|candidate| constant_time_eq(candidate.as_bytes(), expected.as_bytes()))
}

fn extension_request_has_token(req: &Request<Body>, expected: &str) -> bool {
    let headers = req.headers();
    let Ok(authorization) = single_header(headers, header::AUTHORIZATION.as_str()) else {
        return false;
    };
    let Ok(direct) = single_header(headers, "x-swarmotter-auth") else {
        return false;
    };
    let candidate = match (authorization, direct) {
        (Some(value), None) => value.strip_prefix("Bearer "),
        (None, Some(value)) => Some(value),
        (None, None) | (Some(_), Some(_)) => None,
    };
    candidate.is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), expected.as_bytes()))
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn auth_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        envelope::error_to_json("unauthorized", message),
    )
        .into_response()
}

fn browser_security_error(req: &Request<Body>, code: &str, message: &str) -> Response {
    let path = req.uri().path();
    if path == "/transmission/rpc" {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "error": message }).to_string(),
        )
            .into_response();
    }
    if path.starts_with("/api/v2/") {
        return (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Forbidden",
        )
            .into_response();
    }
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "application/json")],
        envelope::error_to_json(code, message),
    )
        .into_response()
}

/// Query params for the delete-torrent endpoint.
#[derive(Debug, Deserialize)]
pub struct DeleteQuery {
    pub delete_data: Option<bool>,
}

/// Parse a canonical v1 or pure-v2 torrent locator from a path segment.
/// The historical function name remains internal to avoid churn in handlers;
/// it accepts the full 40- or 64-character key form rather than truncating a
/// pure-v2 identity into an invalid v1 hash.
pub fn parse_hash(s: &str) -> swarmotter_core::error::Result<TorrentKey> {
    TorrentKey::from_locator(s)
}

// Suppress unused import warnings for handlers used via macro.
#[allow(unused_imports)]
use handlers as _;
