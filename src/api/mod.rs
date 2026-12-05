mod cluster;
pub(crate) mod dto;
mod error;
mod graph;
mod identity;
pub(crate) mod media;
pub(crate) mod media_http;
mod openapi;
pub(crate) mod operations;
pub(crate) mod process;
pub(crate) mod process_dto;
mod zones;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    Json, Router,
    extract::{
        ConnectInfo, DefaultBodyLimit, MatchedPath, Request, State, rejection::JsonRejection,
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tracing::Instrument;
use uuid::Uuid;

use crate::{
    App, LEGACY_API_PREFIX,
    auth::{Identity, Permission, TokenError, TokenUse, hash_password},
    config::{self, SCHEMA, Settings},
    persistence::{Record, Store},
    state::{take_secret, validate, validate_password},
};
pub(crate) use error::ApiError;

pub fn router(app: Arc<App>) -> Router {
    let management = Router::new()
        .route("/config", get(get_config).put(set_config))
        .route("/config/reload", get(reload_config))
        .merge(process::routes())
        .merge(cluster::routes())
        .merge(identity::routes())
        .merge(zones::routes())
        .merge(operations::routes())
        .merge(media::routes())
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    let documentation = Router::new()
        .route("/api/swagger", get(openapi::redirect))
        .route("/api/swagger/", get(openapi::redirect))
        .route("/api/swagger/index.html", get(openapi::index))
        .route("/api/swagger/doc.json", get(openapi::document))
        .route("/api/swagger/openapi.json", get(openapi::download))
        .merge(graph::routes())
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    Router::new()
        .route(
            "/ping",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=UTF-8")],
                    "pong",
                )
            }),
        )
        .route("/api", get(discovery))
        .route("/api/login", post(login))
        .route("/api/login/refresh", get(refresh))
        .merge(documentation)
        .merge(operations::public())
        .route("/api/v3/widget/process/{id}", get(media::widget))
        .nest(LEGACY_API_PREFIX, management)
        .fallback(media_http::public)
        .method_not_allowed_fallback(|| async {
            ApiError::Http(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
        })
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), correlate))
        .with_state(app)
}

async fn correlate(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let id = Uuid::new_v4().to_string();
    let socket = socket_peer(&request);
    let address = forwarded_peer(socket, request.headers(), &app.trusted_proxies);
    let tls = request
        .extensions()
        .get::<ConnectInfo<crate::TlsPeer>>()
        .is_some()
        || (socket.is_some_and(|peer| {
            app.trusted_proxies
                .iter()
                .any(|range| range.contains(&peer))
        }) && address.is_some()
            && request
                .headers()
                .get_all("x-forwarded-proto")
                .iter()
                .eq(std::iter::once(&HeaderValue::from_static("https"))));
    request.extensions_mut().insert(ClientPeer { address, tls });
    let storage_request = request.uri().path().starts_with("/api/v3/fs");
    let upload = matches!(*request.method(), Method::PUT | Method::POST)
        && (request.uri().path().starts_with("/api/v3/fs")
            || !request.uri().path().starts_with("/api"));

    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("<unmatched>", MatchedPath::as_str);
    let span = tracing::info_span!("http", request_id = %id, method = %request.method(), route);
    async move {
        let counter = app.ops.request(storage_request);
        let mut response = if upload {
            next.run(request).await
        } else if let Ok(_limit) = app.requests.try_acquire() {
            match tokio::time::timeout(app.request_timeout, next.run(request)).await {
                Ok(response) => response,
                Err(_) => {
                    ApiError::Http(StatusCode::REQUEST_TIMEOUT, "request timed out").into_response()
                }
            }
        } else {
            ApiError::Http(StatusCode::SERVICE_UNAVAILABLE, "server busy").into_response()
        };
        if let Ok(value) = HeaderValue::from_str(&id) {
            response.headers_mut().insert("x-request-id", value);
        }
        response
            .headers_mut()
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            "x-content-type-options",
            HeaderValue::from_static("nosniff"),
        );
        counter.status(response.status().as_u16());
        if storage_request && response.status().is_server_error() {
            app.ops.emit("storage", "failure", "", "");
        }
        tracing::debug!(status = response.status().as_u16(), "request completed");
        response
    }
    .instrument(span)
    .await
}

#[derive(Clone, Copy)]
struct ClientPeer {
    address: Option<IpAddr>,
    tls: bool,
}

fn forwarded_peer(
    socket: Option<IpAddr>,
    headers: &HeaderMap,
    trusted: &[ipnet::IpNet],
) -> Option<IpAddr> {
    let socket = socket?;
    let known = |ip: &IpAddr| trusted.iter().any(|range| range.contains(ip));
    if !known(&socket) {
        return Some(socket);
    }
    let lines: Vec<_> = headers.get_all("x-forwarded-for").iter().take(5).collect();
    if lines.len() > 4 || lines.iter().map(|header| header.len()).sum::<usize>() > 1024 {
        return None;
    }
    let mut hops = 0;
    for line in lines.into_iter().rev() {
        for value in line.to_str().ok()?.rsplit(',') {
            hops += 1;
            if hops > 16 {
                return None;
            }
            let candidate = value.trim().parse::<IpAddr>().ok()?.to_canonical();
            if !known(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn peer(request: &Request) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ClientPeer>()
        .map_or_else(|| socket_peer(request), |peer| peer.address)
}

fn secure_transport(request: &Request) -> bool {
    request.extensions().get::<ClientPeer>().map_or_else(
        || {
            request
                .extensions()
                .get::<ConnectInfo<crate::TlsPeer>>()
                .is_some()
        },
        |peer| peer.tls,
    )
}

fn socket_peer(request: &Request) -> Option<IpAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_canonical())
        .or_else(|| {
            request
                .extensions()
                .get::<ConnectInfo<crate::TlsPeer>>()
                .map(|info| info.0.0.ip().to_canonical())
        })
}

async fn read_settings(app: &App) -> Result<(Record, Settings), ApiError> {
    let record = app.store.read().await?;
    let settings = Settings::read(&app.effective(&record)?)
        .map_err(|field| ApiError::validation(field, "invalid value"))?;
    Ok((record, settings))
}

fn check_network(
    settings: &Settings,
    request: &Request,
    peer: Option<IpAddr>,
) -> Result<(), ApiError> {
    let network = if secure_transport(request) {
        &settings.api.access.https
    } else {
        &settings.api.access.http
    };
    let matches = |ranges: &[ipnet::IpNet]| {
        peer.is_some_and(|peer| ranges.iter().any(|range| range.contains(&peer)))
    };
    if network.block.as_deref().is_some_and(matches)
        || network
            .allow
            .as_deref()
            .is_some_and(|allow| !allow.is_empty() && !matches(allow))
    {
        return Err(ApiError::forbidden("access denied"));
    }
    Ok(())
}

async fn identify(
    app: &App,
    record: &Record,
    settings: &Settings,
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    purpose: TokenUse,
) -> Result<Identity, ApiError> {
    if let Some(token) = bearer(headers) {
        return bearer_identity(app, record, settings, token, purpose)
            .await
            .map(|(identity, _)| identity);
    }
    if purpose == TokenUse::Access {
        let loopback = peer.is_some_and(|ip| ip.is_loopback());
        if app.cluster.is_none()
            && ((!settings.api.auth.enable && (loopback || app.environment.allow_insecure))
                || (loopback && settings.api.auth.disable_localhost))
        {
            return Ok(Identity::TrustedLocalClient);
        }
    }
    Ok(Identity::Anonymous)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::AUTHORIZATION)
        .iter()
        .filter_map(|header| header.to_str().ok()?.strip_prefix("Bearer "))
        .find(|token| !token.is_empty())
}

async fn bearer_identity(
    app: &App,
    record: &Record,
    settings: &Settings,
    token: &str,
    purpose: TokenUse,
) -> Result<(Identity, Option<crate::auth0::Session>), ApiError> {
    let token = app
        .auth
        .authenticate(token, purpose)
        .map_err(|error| match error {
            TokenError::Invalid => invalid_token(),
            TokenError::WrongUse => ApiError::forbidden("invalid token"),
        })?;
    if token.auth0.as_ref().is_some_and(|session| {
        !settings
            .api
            .auth
            .auth0
            .permits(&settings.api.auth.username, &token.subject, session)
    }) {
        return Err(invalid_token());
    }
    let identity = if token.subject == settings.api.auth.username {
        if record.generation.as_deref() != Some(token.generation.as_str()) {
            return Err(invalid_token());
        }
        Identity::Administrator
    } else {
        let account = managed_principal(app, &token.subject)
            .await?
            .ok_or_else(invalid_token)?;
        if account.generation != token.generation {
            return Err(invalid_token());
        }
        Identity::Managed(account)
    };
    Ok((identity, token.auth0))
}

async fn managed_principal(
    app: &App,
    username: &str,
) -> Result<Option<crate::iam::Principal>, ApiError> {
    if let Some(cluster) = &app.cluster {
        match cluster.identity(username).await? {
            Some(identity) => Ok(crate::iam::Principal::from_account(
                identity.account,
                identity.rules,
            )?),
            None => Ok(None),
        }
    } else {
        Ok(app.iam.principal(username).await?)
    }
}

fn invalid_token() -> ApiError {
    ApiError::Http(StatusCode::UNAUTHORIZED, "invalid token")
}

async fn authorize(
    State(app): State<Arc<App>>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let path = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map_or(request.uri().path(), |uri| uri.0.path());
    let process_route = path.starts_with("/api/v3/process")
        || path.starts_with("/api/v3/metadata")
        || path.starts_with("/api/v3/report")
        || path.starts_with("/api/v3/skills");
    let reload = path.ends_with("/config/reload");
    let probe = path
        .strip_prefix("/api/v3/process/")
        .and_then(|suffix| suffix.split_once('/'))
        .is_some_and(|(_, operation)| operation == "probe");
    let cluster_probe = path
        .strip_prefix("/api/v3/cluster/process/")
        .and_then(|suffix| suffix.split_once('/'))
        .is_some_and(|(_, operation)| operation == "probe");
    let playout_write = playout_resource(path, request.method()).is_some_and(|(_, write)| write);
    let read_post = matches!(path, "/api/v3/metrics" | "/api/graph/query")
        || path.starts_with("/api/v3/events")
        || path.starts_with("/api/v3/cluster/events");
    let write = (matches!(
        *request.method(),
        Method::PUT | Method::POST | Method::DELETE
    ) && !read_post)
        || reload
        || probe
        || cluster_probe
        || playout_write;
    // Serialize policy decisions and writes so a request cannot write with a stale policy.
    let _guard = if write
        && [
            "/api/v3/config",
            "/api/v3/iam",
            "/api/v3/zone",
            "/api/v3/cluster/iam",
        ]
        .iter()
        .any(|prefix| path.starts_with(prefix))
    {
        Some(app.writes.lock().await)
    } else {
        None
    };
    let (record, settings) = read_settings(&app).await?;
    let source = peer(&request);
    check_network(&settings, &request, source)?;
    let identity = identify(
        &app,
        &record,
        &settings,
        request.headers(),
        source,
        TokenUse::Access,
    )
    .await?;
    let permission = match (process_route, write) {
        (true, true) => Permission::WriteProcess,
        (true, false) => Permission::ReadProcess,
        (false, true) => Permission::WriteConfig,
        (false, false) => Permission::ReadConfig,
    };
    if !identity.permits(permission)
        && !managed_route(&identity, path, request.uri(), request.method(), write)
    {
        return Err(ApiError::forbidden("access denied"));
    }
    if write && settings.api.read_only {
        return Err(
            if reload || path == "/api/v3/config" || process_route || cluster_probe || playout_write
            {
                ApiError::not_found()
            } else {
                ApiError::Http(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
            },
        );
    }
    if app.cluster.is_some()
        && write
        && (path == "/api/v3/process" || path.starts_with("/api/v3/process/"))
        && path != "/api/v3/process/probe"
        && path != "/api/v3/process/validate"
        && !probe
    {
        return Err(ApiError::Http(
            StatusCode::CONFLICT,
            "use the cluster process API to change desired state",
        ));
    }
    if reload && request.method() == Method::HEAD {
        return Err(ApiError::Http(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method Not Allowed",
        ));
    }
    if process_route {
        let owner = identity.name().map(str::to_owned).unwrap_or_else(|| {
            if settings.api.auth.username.is_empty() {
                "$root".into()
            } else {
                settings.api.auth.username
            }
        });
        request.extensions_mut().insert(process::Caller(owner));
    }
    request.extensions_mut().insert(identity);
    Ok(next.run(request).await)
}

fn playout_resource<'a>(path: &'a str, method: &Method) -> Option<(&'a str, bool)> {
    let path = path.strip_prefix("/api/v3/")?;
    let path = path.strip_prefix("cluster/").unwrap_or(path);
    let (id, rest) = path.strip_prefix("process/")?.split_once("/playout/")?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    let (input, operation) = rest.split_once('/')?;
    if input.is_empty() {
        return None;
    }
    match (method, operation) {
        (&Method::GET | &Method::HEAD, "status") => Some((id, false)),
        (&Method::GET | &Method::HEAD, "reopen" | "errorframe/encode")
        | (&Method::PUT, "stream") => Some((id, true)),
        (&Method::GET | &Method::HEAD, operation) if operation.starts_with("keyframe/") => {
            Some((id, false))
        }
        (&Method::PUT | &Method::POST, operation) if operation.starts_with("errorframe/") => {
            Some((id, true))
        }
        _ => None,
    }
}

fn managed_route(
    identity: &Identity,
    path: &str,
    uri: &axum::http::Uri,
    method: &Method,
    write: bool,
) -> bool {
    if identity.name().is_none() {
        return false;
    }
    let domain = media::query_uri(uri, "domain").unwrap_or_default();
    let action = if write { "write" } else { "read" };
    if let Some((id, _)) = playout_resource(path, method) {
        return percent_encoding::percent_decode_str(id)
            .decode_utf8()
            .is_ok_and(|id| identity.allows(&domain, "process", &id, action));
    }
    let Some(path) = path.strip_prefix("/api/v3/") else {
        return path.starts_with("/api/swagger") || path.starts_with("/api/graph");
    };
    let (group, rest) = path.split_once('/').unwrap_or((path, ""));
    let component = rest.split('/').next().unwrap_or_default();
    let resource = percent_encoding::percent_decode_str(component).decode_utf8();
    let Ok(resource) = resource else {
        return false;
    };
    match (group, rest) {
        ("process", "") if !write => true,
        ("report", "process") if !write => true,
        ("process", "") if *method == Method::POST => true,
        ("process", "probe" | "validate") if write => false,
        ("process", _) if write => {
            (matches!(*method, Method::PUT | Method::DELETE) && !rest.contains('/')
                || rest.strip_suffix("/command").is_some()
                || (*method == Method::GET && rest.ends_with("/probe")))
                && identity.allows(&domain, "process", &resource, action)
        }
        ("process", _) => identity.allows(&domain, "process", &resource, action),
        ("iam", "me") if !write => true,
        ("iam", _) => iam_route(rest, method),
        ("cluster", _) if rest.starts_with("iam/") => iam_route(&rest["iam/".len()..], method),
        ("cluster", "db/user" | "db/policies" | "db/process") if !write => true,
        ("cluster", _)
            if !write && (rest.starts_with("db/user/") || rest.starts_with("db/process/")) =>
        {
            true
        }
        ("zone", "") if !write => true,
        ("zone", _) if !write => {
            &*resource == crate::zone::DEFAULT
                || identity.allows(&domain, "zone", &resource, action)
        }
        ("session", _) if write && rest.starts_with("token/") && *method == Method::PUT => true,
        ("fs", _) if !rest.is_empty() && rest.contains('/') => {
            if write && rest.ends_with('/') {
                return false;
            }
            let path = percent_encoding::percent_decode_str(rest).decode_utf8();
            path.is_ok_and(|path| identity.allows(&domain, "fs", &format!("/{path}"), action))
        }
        (
            "metrics" | "log" | "alias" | "rtmp" | "srt" | "session" | "config" | "metadata"
            | "skills",
            _,
        ) if !write => {
            let api_domain = media::query_uri(uri, "apidomain").unwrap_or(domain);
            identity.allows(&api_domain, "api", &format!("/api/v3/{path}"), action)
        }
        _ => false,
    }
}

fn iam_route(path: &str, method: &Method) -> bool {
    match path {
        "policies" => matches!(*method, Method::GET | Method::HEAD),
        "user" => matches!(*method, Method::GET | Method::HEAD | Method::POST),
        _ => path
            .strip_prefix("user/")
            .is_some_and(|path| match path.split_once('/') {
                None => matches!(
                    *method,
                    Method::GET | Method::HEAD | Method::PUT | Method::DELETE
                ),
                Some((_, "policy")) => *method == Method::PUT,
                Some(_) => false,
            }),
    }
}

async fn discovery(
    State(app): State<Arc<App>>,
    request: Request,
) -> Result<Json<dto::Discovery<'static>>, ApiError> {
    let (record, settings) = read_settings(&app).await?;
    let source = peer(&request);
    check_network(&settings, &request, source)?;
    let full = identify(
        &app,
        &record,
        &settings,
        request.headers(),
        source,
        TokenUse::Access,
    )
    .await?
    .permits(Permission::ReadDiscovery);
    let local_login = record.password_hash.is_some();
    let mut auths = Vec::new();
    if local_login {
        auths.push("localjwt".to_owned());
    }
    auths.extend(settings.api.auth.auth0.discovery());
    let node = if full {
        Some(dto::Node {
            id: settings.id,
            name: settings.name,
            created_at: app
                .started_at
                .format(&Rfc3339)
                .map_err(|_| ApiError::Internal("timestamp"))?,
            uptime_seconds: (OffsetDateTime::now_utc() - app.started_at)
                .whole_seconds()
                .max(0),
            resources: {
                let host = app.ops.host();
                dto::Resources {
                    ncpu: host.logical_cpus.max(1),
                    cpu_limit: host
                        .effective_cpus
                        .map_or(0, |limit| (limit * 100.0) as u64),
                    cpu_used: host.host_cpu_percent.map_or(0, |usage| usage as u64),
                    memory_total_bytes: host.total_memory.unwrap_or_default(),
                    memory_limit_bytes: host.cgroup_memory_limit.unwrap_or_default(),
                    memory_used_bytes: host.cgroup_memory_used.unwrap_or_default(),
                    ..Default::default()
                }
            },
        })
    } else {
        None
    };
    let transports =
        app.media
            .transport
            .as_ref()
            .map_or_else(dto::Transports::default, |transport| dto::Transports {
                rtmp: transport.plain_rtmp_enabled(),
                rtmps: transport.enabled("rtmps"),
                srt: transport.enabled("srt"),
                http_flv: transport.flv_mount().is_some(),
            });
    Ok(Json(dto::Discovery {
        app: "datarhei-core",
        auths,
        version: if full {
            dto::Version::full()
        } else {
            dto::Version {
                number: concat!(env!("CARGO_PKG_VERSION_MAJOR"), ".0.0"),
                build: None,
            }
        },
        node,
        capabilities: dto::Capabilities {
            schema_version: 1,
            product: "castvane",
            api_version: 3,
            api_prefix: LEGACY_API_PREFIX,
            configuration: true,
            configuration_write: !settings.api.read_only,
            process_engine: true,
            local_login,
            media: true,
            clustering: app.cluster.is_some(),
            graphql: true,
            playout: app.processes.playout_available().await,
            transports,
        },
    }))
}

fn build_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" if cfg!(windows) => "windows/amd64",
        "x86_64" => "linux/amd64",
        "aarch64" if cfg!(windows) => "windows/arm64",
        "aarch64" => "linux/arm64",
        other => other,
    }
}

async fn login(
    State(app): State<Arc<App>>,
    request: Request,
) -> Result<Json<dto::Tokens>, ApiError> {
    use axum::{RequestExt, body::HttpBody};
    let peer = peer(&request).ok_or_else(|| ApiError::forbidden("access denied"))?;
    let (record, settings) = read_settings(&app).await?;
    check_network(&settings, &request, Some(peer))?;
    if !app.auth.allow_attempt(peer) {
        return Err(ApiError::Throttled);
    }
    let auth0_token = settings
        .api
        .auth
        .auth0
        .enable
        .then(|| bearer(request.headers()).map(str::to_owned))
        .flatten();
    if let Some(token) = &auth0_token
        && request.body().size_hint().exact() == Some(0)
    {
        return exchange_auth0(&app, &record, &settings, token).await;
    }
    let Json(credentials): Json<dto::Login> = request
        .extract()
        .await
        .map_err(|_| ApiError::forbidden("access denied"))?;
    if let Some(token) = &auth0_token
        && credentials.is_empty()
    {
        return exchange_auth0(&app, &record, &settings, token).await;
    }
    let (username, password) = credentials
        .into_credentials()
        .ok_or_else(|| ApiError::forbidden("access denied"))?;
    let invalid = || ApiError::forbidden("invalid username or password");
    if username.len() > 128 || password.len() > 1024 {
        return Err(invalid());
    }
    let account = if username == settings.api.auth.username {
        record.password_hash.zip(record.generation)
    } else if let Some(cluster) = &app.cluster {
        cluster
            .identity(&username)
            .await?
            .map(|identity| identity.account)
            .filter(|account| account.active)
            .map(|account| (account.password_hash, account.generation))
    } else {
        app.iam
            .get(&username)
            .await?
            .filter(|account| account.active)
            .map(|account| (account.password_hash, account.generation))
    };
    if !app
        .auth
        .verify(password, account.as_ref().map(|(hash, _)| hash.as_str()))
        .await
        .map_err(|_| ApiError::Throttled)?
    {
        return Err(invalid());
    }
    let (_, generation) = account.ok_or_else(invalid)?;
    let generation = generation.as_str();
    tokens(&app, &settings, &username, generation, None)
}

async fn exchange_auth0(
    app: &App,
    record: &Record,
    settings: &Settings,
    token: &str,
) -> Result<Json<dto::Tokens>, ApiError> {
    let invalid = || ApiError::forbidden("invalid token");
    let (username, session) = app
        .auth0
        .exchange(&settings.api.auth.auth0, &settings.api.auth.username, token)
        .await
        .map_err(|error| match error {
            crate::auth0::Error::Invalid => invalid(),
            crate::auth0::Error::Unavailable => ApiError::Http(
                StatusCode::SERVICE_UNAVAILABLE,
                "identity provider unavailable",
            ),
        })?;
    let generation = if username == settings.api.auth.username {
        record.generation.clone()
    } else {
        managed_principal(app, &username)
            .await?
            .map(|account| account.generation)
    }
    .ok_or_else(invalid)?;
    tokens(app, settings, &username, &generation, Some(session))
}

fn tokens(
    app: &App,
    settings: &Settings,
    username: &str,
    generation: &str,
    session: Option<crate::auth0::Session>,
) -> Result<Json<dto::Tokens>, ApiError> {
    let ttl = &settings.api.auth.jwt;
    Ok(Json(dto::Tokens {
        access_token: issue(
            app,
            username,
            generation,
            TokenUse::Access,
            ttl.access_ttl_sec,
            session.clone(),
        )?,
        refresh_token: issue(
            app,
            username,
            generation,
            TokenUse::Refresh,
            ttl.refresh_ttl_sec,
            session,
        )?,
    }))
}

async fn refresh(
    State(app): State<Arc<App>>,
    request: Request,
) -> Result<Json<dto::Refreshed>, ApiError> {
    let (record, settings) = read_settings(&app).await?;
    check_network(&settings, &request, peer(&request))?;
    let token = bearer(request.headers()).ok_or_else(|| ApiError::forbidden("access denied"))?;
    let (identity, session) =
        bearer_identity(&app, &record, &settings, token, TokenUse::Refresh).await?;
    let (name, generation) = match &identity {
        Identity::Administrator => (
            settings.api.auth.username.as_str(),
            record.generation.as_deref().ok_or_else(invalid_token)?,
        ),
        Identity::Managed(identity) => (identity.name.as_str(), identity.generation.as_str()),
        _ => return Err(ApiError::forbidden("access denied")),
    };
    Ok(Json(dto::Refreshed {
        access_token: issue(
            &app,
            name,
            generation,
            TokenUse::Access,
            settings.api.auth.jwt.access_ttl_sec,
            session,
        )?,
    }))
}

fn issue(
    app: &App,
    username: &str,
    generation: &str,
    purpose: TokenUse,
    ttl: i64,
    session: Option<crate::auth0::Session>,
) -> Result<String, ApiError> {
    app.auth
        .issue_with_ttl(username, generation, purpose, ttl, session)
        .map_err(|error| match error {
            crate::auth::IssueError::Expired => invalid_token(),
            crate::auth::IssueError::Signing => ApiError::Internal("token signing"),
        })
}

async fn get_config(State(app): State<Arc<App>>) -> Result<Response, ApiError> {
    let record = app.store.read().await?;
    let mut config = app.effective(&record)?;
    config::normalize_response_arrays(&mut config)?;
    config::redact(&mut config);
    config["created_at"] = Value::String(record.created_at.clone());
    let loaded_at = app.loaded_at.read().await;
    Ok(Json(dto::Configuration {
        created_at: &record.created_at,
        updated_at: &record.updated_at,
        loaded_at: &loaded_at,
        config,
        overrides: app.environment.override_names(),
    })
    .into_response())
}

async fn set_config(
    State(app): State<Arc<App>>,
    axum::Extension(actor): axum::Extension<Identity>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<&'static str>, ApiError> {
    let Json(patch) = body?;
    let patch = config::migrate_patch(patch)
        .ok_or_else(|| ApiError::bad_request("invalid config version"))?;
    let mut tx = app.store.write().await?;
    let record = Store::read_for_write(&mut tx)
        .await?
        .ok_or(ApiError::Internal("missing configuration"))?;
    let mut document = serde_json::from_str(&record.document)?;
    config::merge(&mut document, patch).map_err(|error| match error {
        config::InvalidField::Type => ApiError::bad_request("invalid JSON field type"),
        config::InvalidField::Limit(field, detail) => ApiError::validation(field, detail),
    })?;
    let password = take_secret(&mut document, "/api/auth/password");
    if take_secret(&mut document, "/api/auth/jwt/secret").is_some() {
        return Err(ApiError::validation(
            "api.auth.jwt.secret",
            "configure the signing key via CORE_API_AUTH_JWT_SECRET",
        ));
    }
    let effective = app.environment.apply(document.clone());
    let settings = validate(
        &effective,
        password.is_some() || record.password_hash.is_some(),
    )
    .map_err(|field| ApiError::validation(field, "invalid value"))?;
    let collides: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM iam_identity WHERE name = ?)")
            .bind(&settings.api.auth.username)
            .fetch_one(&mut *tx)
            .await?;
    if collides {
        return Err(ApiError::validation(
            "api.auth.username",
            "name belongs to a managed identity",
        ));
    }
    crate::engine::Options::from_document(&effective, &app.environment.engine)
        .map_err(|error| ApiError::validation("ffmpeg", error.public()))?;
    crate::media::validate_settings(&effective)
        .map_err(|_| ApiError::validation("storage", "invalid media settings"))?;
    crate::certificates::Acme::parse(&effective, &app.environment.db)
        .map_err(|field| ApiError::validation(field, "invalid ACME configuration"))?;
    let new_address = config::address(&settings.address)
        .map_err(|_| ApiError::validation("address", "invalid value"))?;
    if (!app.listening_address().await.ip().is_loopback() || !new_address.ip().is_loopback())
        && !settings.api.auth.enable
        && !app.environment.allow_insecure
    {
        return Err(ApiError::validation(
            "api.auth.enable",
            "authentication required for external listeners",
        ));
    }
    if let Some(password) = password {
        if app.environment.password_is_managed() {
            return Err(ApiError::validation(
                "api.auth.password",
                "managed by environment",
            ));
        }
        validate_password(&password)
            .map_err(|_| ApiError::validation("api.auth.password", "requires 12–1024 bytes"))?;
        let hash = hash_password(password).await.map_err(ApiError::Internal)?;
        Store::save_password(&mut tx, &hash, &Uuid::new_v4().to_string()).await?;
    } else if let Some(hash) = &record.password_hash {
        let previous = Settings::read(&app.effective(&record)?)
            .map_err(|field| ApiError::validation(field, "invalid value"))?;
        if previous.api.auth.username != settings.api.auth.username {
            Store::save_password(&mut tx, hash, &Uuid::new_v4().to_string()).await?;
        }
    }
    if document.to_string().len() > 128 * 1024 {
        return Err(ApiError::validation(
            "config",
            "stored configuration exceeds 128 KiB",
        ));
    }
    let now = timestamp()?;
    Store::save(&mut tx, SCHEMA, &document, &record.created_at, &now).await?;
    operations::record(
        &mut tx,
        "configuration",
        "update",
        Some(actor.name().unwrap_or("$root")),
        None,
    )
    .await?;
    tx.commit().await?;
    app.ops.emit("configuration", "update", "", "");
    Ok(Json("OK"))
}

async fn reload_config(State(app): State<Arc<App>>) -> Result<Json<&'static str>, ApiError> {
    let (record, settings) = read_settings(&app).await?;
    let effective = app.effective(&record)?;
    let engine = crate::engine::Options::from_document(&effective, &app.environment.engine)
        .map_err(|error| ApiError::validation("ffmpeg", error.public()))?;
    validate(&effective, record.password_hash.is_some())
        .map_err(|field| ApiError::validation(field, "invalid value"))?;
    let address = config::address(&settings.address)
        .map_err(|_| ApiError::validation("address", "invalid value"))?;
    app.reload_address(address)
        .await
        .map_err(|detail| ApiError::validation("address", detail))?;
    app.processes
        .options(engine.with_media(app.media.endpoints(app.media_address().await, true)));
    (app.on_reload)(&settings.log.level);
    *app.loaded_at.write().await = timestamp()?;
    app.ops.emit("configuration", "reload", "", "");
    Ok(Json("OK"))
}

fn timestamp() -> Result<String, ApiError> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| ApiError::Internal("timestamp"))
}
