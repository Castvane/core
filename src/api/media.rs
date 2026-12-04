use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{OriginalUri, Path, Request, State},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiError, media_http};
use crate::{
    App,
    media::{
        Media, Mount,
        alias::Rule,
        sessions::TokenRequest,
        storage::{Error, Key, Meta, now_secs},
        transport::{Connection, Transport},
    },
};

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        match error {
            Error::Invalid => Self::bad_request("invalid media path or setting"),
            Error::Missing => Self::Http(StatusCode::NOT_FOUND, "file not found"),
            Error::Forbidden => Self::forbidden("access denied"),
            Error::Full => Self::Http(
                StatusCode::INSUFFICIENT_STORAGE,
                "storage or connection capacity exceeded",
            ),
            Error::Changed => Self::Http(
                StatusCode::PRECONDITION_FAILED,
                "object changed during request",
            ),
            Error::Unavailable => {
                Self::Http(StatusCode::SERVICE_UNAVAILABLE, "media service unavailable")
            }
            Error::Interrupted => {
                Self::Http(StatusCode::REQUEST_TIMEOUT, "media transfer interrupted")
            }
        }
    }
}

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/fs", get(filesystems).put(operation))
        .route("/fs/{storage}", get(files).delete(delete_many))
        .route(
            "/fs/{storage}/{*path}",
            get(get_file).put(put_file).delete(delete_file),
        )
        .route("/fs/{storage}/", get(files).delete(delete_many))
        .route("/rtmp", get(rtmp_list))
        .route("/rtmp/channels", get(rtmp_channels))
        .route("/rtmp/disconnect", put(rtmp_disconnect))
        .route("/srt", get(srt_list))
        .route("/srt/channels", get(srt_channels))
        .route("/srt/disconnect", put(srt_disconnect))
        .route("/session", get(session_summary))
        .route("/session/active", get(session_active))
        .route("/session/token/{username}", put(tokens))
        .route("/alias", get(aliases).post(alias_add).put(alias_replace))
        .route(
            "/alias/rule",
            get(alias_get).put(alias_update).delete(alias_delete),
        )
        .route(
            "/process/{id}/playout/{input}/status",
            get(playout).layer(Extension(PlayoutOperation::Status)),
        )
        .route(
            "/process/{id}/playout/{input}/reopen",
            get(playout).layer(Extension(PlayoutOperation::Reopen)),
        )
        .route(
            "/process/{id}/playout/{input}/stream",
            put(playout).layer(Extension(PlayoutOperation::Switch)),
        )
        .route(
            "/process/{id}/playout/{input}/keyframe/{*name}",
            get(playout).layer(Extension(PlayoutOperation::Keyframe)),
        )
        .route(
            "/process/{id}/playout/{input}/errorframe/encode",
            get(playout).layer(Extension(PlayoutOperation::ErrorFrame)),
        )
        .route(
            "/process/{id}/playout/{input}/errorframe/{*name}",
            put(playout)
                .post(playout)
                .layer(Extension(PlayoutOperation::ErrorFrame)),
        )
}

fn json_body<T>(
    value: Result<Json<T>, axum::extract::rejection::JsonRejection>,
) -> Result<T, ApiError> {
    value
        .map(|Json(v)| v)
        .map_err(|_| ApiError::bad_request("invalid JSON"))
}

pub(super) fn query(request: &Request, field: &str) -> Option<String> {
    query_uri(request.uri(), field)
}

pub(super) fn query_uri(uri: &Uri, field: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .take(40)
        .find(|(key, _)| key == field)
        .map(|(_, value)| value.into_owned())
}

type JsonResponse = Result<Json<Value>, ApiError>;

async fn filesystems(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    let detail = query(&request, "usage").as_deref() == Some("true");
    let mut result = Vec::new();
    for mount in app.media.mounts.values() {
        let mut entry = json!({"name":mount.name,"type":mount.kind,"mount":mount.prefix});
        if detail {
            entry["usage"] = serde_json::to_value(mount.backend.usage().await?)?;
            entry["capabilities"] = json!({"range":true,"streaming":true,"atomic_replace":true,
                "persistent":mount.kind!="mem","multipart":mount.kind=="s3"});
        }
        result.push(entry);
    }
    Ok(Json(json!(result)))
}

async fn files(
    State(app): State<Arc<App>>,
    Path(storage): Path<String>,
    Extension(actor): Extension<crate::auth::Identity>,
    request: Request,
) -> JsonResponse {
    let mount = app.media.get(&storage)?;
    let domain = query(&request, "domain").unwrap_or_default();
    let files = select(mount, request.uri(), false).await?;
    Ok(Json(json!(
        files
            .iter()
            .filter(|meta| actor.allows(
                &domain,
                "fs",
                &format!("/{storage}/{}", meta.key.as_str()),
                "read"
            ))
            .map(|meta| json!({"name":format!("/{}",meta.key.as_str()),
        "size_bytes":meta.size,"last_modified":now_secs(meta.modified)}))
            .collect::<Vec<_>>()
    )))
}

pub(crate) async fn select(
    mount: &Mount,
    uri: &Uri,
    deleting: bool,
) -> Result<Vec<Meta>, ApiError> {
    let pattern = query_uri(uri, "glob").or_else(|| query_uri(uri, "pattern"));
    if deleting && pattern.as_ref().is_none_or(|v| v.is_empty()) {
        return Err(ApiError::bad_request("a glob pattern is required"));
    }
    let pattern = pattern
        .filter(|v| !v.is_empty())
        .map(|v| glob::Pattern::new(v.trim_start_matches('/')))
        .transpose()
        .map_err(|_| Error::Invalid)?;
    let number = |name: &str| -> Result<Option<i64>, ApiError> {
        query_uri(uri, name)
            .filter(|v| !v.is_empty())
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| ApiError::bad_request("invalid file filter"))
            })
            .transpose()
    };
    // The legacy API uses non-positive sizes to leave the bound open.
    let min = number("size_min")?
        .filter(|&value| value > 0)
        .map(|value| value as u64);
    let max = number("size_max")?
        .filter(|&value| value > 0)
        .map(|value| value as u64);
    let from = number("lastmod_start")?.map(i128::from);
    let to = number("lastmod_end")?.map(i128::from);
    let matching = glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    };
    let mut items = mount.backend.list().await?;
    items.retain(|meta| {
        let modified = i128::from(now_secs(meta.modified));
        pattern
            .as_ref()
            .is_none_or(|p| p.matches_with(meta.key.as_str(), matching))
            && min.is_none_or(|n| meta.size >= n)
            && max.is_none_or(|n| meta.size <= n)
            && from.is_none_or(|n| modified >= n)
            && to.is_none_or(|n| modified <= n)
    });
    match query_uri(uri, "sort").as_deref() {
        Some("size") => items.sort_by_key(|m| m.size),
        Some("name") => items.sort_by(|a, b| a.key.cmp(&b.key)),
        _ => items.sort_by_key(|m| m.modified),
    }
    if query_uri(uri, "order").as_deref() == Some("desc") {
        items.reverse();
    }
    Ok(items)
}

async fn delete_many(
    State(app): State<Arc<App>>,
    Path(storage): Path<String>,
    request: Request,
) -> JsonResponse {
    let mount = app.media.get(&storage)?;
    let mut deleted = Vec::new();
    for item in select(mount, request.uri(), true).await? {
        // A concurrent replacement may no longer match the selected size or date filters.
        match mount.backend.delete_unchanged(&item).await {
            Ok(()) => {}
            Err(Error::Changed | Error::Missing) => continue,
            Err(error) => return Err(error.into()),
        }
        let name = format!("/{}", item.key.as_str());
        app.ops.emit("media", "remove", &name, &storage);
        deleted.push(name);
    }
    Ok(Json(json!(deleted)))
}

async fn get_file(
    State(app): State<Arc<App>>,
    Path((storage, path)): Path<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let mount = app.media.get(&storage)?;
    let params = media_http::parameters(request.uri().query());
    media_http::serve(
        &app.media,
        mount,
        Key::parse(&path)?,
        request.headers(),
        request.method(),
        params,
        None,
    )
    .await
}

async fn put_file(
    State(app): State<Arc<App>>,
    Path((storage, path)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> Result<Response, ApiError> {
    let mount = app.media.get(&storage)?;
    let key = Key::parse(&path)?;
    let mut response = media_http::write(&app.media, mount, &key, request.into_body()).await?;
    media_http::add(response.headers_mut(), header::CONTENT_LOCATION, uri.path());
    app.ops.emit(
        "media",
        if response.status() == StatusCode::CREATED {
            "add"
        } else {
            "replace"
        },
        &format!("/{}", key.as_str()),
        &storage,
    );
    Ok(response)
}

async fn delete_file(
    State(app): State<Arc<App>>,
    Path((storage, path)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let key = Key::parse(&path)?;
    app.media.get(&storage)?.backend.delete(&key).await?;
    let name = format!("/{}", key.as_str());
    app.ops.emit("media", "remove", &name, &storage);
    Ok(format!("Deleted: {name}").into_response())
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Operation {
    operation: String,
    source: String,
    target: String,
    #[serde(default)]
    bandwidth_limit_kbit: u64,
}

async fn operation(
    State(app): State<Arc<App>>,
    data: Result<Json<Operation>, axum::extract::rejection::JsonRejection>,
) -> JsonResponse {
    execute_operation(&app.media, json_body(data)?).await?;
    Ok(Json(json!("OK")))
}

pub(crate) async fn execute_operation(media: &Media, data: Operation) -> Result<(), ApiError> {
    if !matches!(data.operation.as_str(), "copy" | "move") {
        return Err(ApiError::bad_request("invalid operation"));
    }
    let resolve = |address: &str| -> Result<(&Mount, Key), ApiError> {
        let (storage, path) = address
            .split_once(':')
            .ok_or(ApiError::bad_request("missing filesystem prefix"))?;
        Ok((media.get(storage)?, Key::parse(path)?))
    };
    let (from, source) = resolve(&data.source)?;
    let (to, target) = resolve(&data.target)?;
    if from.name == to.name && source == target {
        return Ok(());
    }
    let _slot = media.uploads.try_acquire().map_err(|_| Error::Full)?;
    let meta = from.backend.stat(&source).await?;
    let mut read = from.backend.read(&meta, 0..meta.size).await?;
    let size = meta.size;
    let read = Box::pin(async_stream::try_stream! {
        let mut remaining = size;
        while let Some(chunk) = read.next().await {
            let chunk = chunk?;
            remaining = remaining.checked_sub(chunk.len() as u64).ok_or(Error::Changed)?;
            yield chunk;
        }
        if remaining != 0 {
            Err(Error::Changed)?;
        }
    });
    let stream = media_http::transfer_stream(
        read,
        media.stop.clone(),
        None,
        data.bandwidth_limit_kbit.saturating_mul(125),
    );
    to.backend.put(&target, stream).await?;
    if data.operation == "move" {
        from.backend.delete_unchanged(&meta).await?;
    }
    Ok(())
}

fn transport(app: &App) -> Result<&Transport, ApiError> {
    app.media.transport.as_ref().ok_or_else(ApiError::not_found)
}

async fn rtmp_list(State(app): State<Arc<App>>) -> JsonResponse {
    let connections = transport(&app)?.connections("rtmp").await?;
    Ok(Json(json!(
        connections
            .iter()
            .filter(|c| c.publisher)
            .map(|c| json!({"name":format!("/{}",c.path)}))
            .collect::<Vec<_>>()
    )))
}

async fn rtmp_channels(State(app): State<Arc<App>>) -> JsonResponse {
    channels(&app, "rtmp", false).await
}

async fn srt_channels(State(app): State<Arc<App>>) -> JsonResponse {
    channels(&app, "srt", false).await
}

async fn srt_list(State(app): State<Arc<App>>) -> JsonResponse {
    channels(&app, "srt", true).await
}

async fn channels(app: &App, protocol: &str, old_srt: bool) -> JsonResponse {
    let connections = transport(app)?.connections(protocol).await?;
    let mut grouped = BTreeMap::<&str, Vec<&Connection>>::new();
    for connection in &connections {
        grouped
            .entry(&connection.path)
            .or_default()
            .push(connection);
    }
    let mut result = Vec::new();
    for (path, group) in grouped {
        let Some(publisher) = group.iter().find(|c| c.publisher) else {
            continue;
        };
        let subscribers = group.iter().filter(|c| !c.publisher);
        if old_srt {
            let mut ids = Vec::new();
            let mut stats = serde_json::Map::new();
            let mut publisher_id = 0;
            for conn in group {
                let id = uuid::Uuid::parse_str(&conn.id)
                    .map_err(|_| Error::Unavailable)?
                    .as_u128() as u32;
                if conn.publisher {
                    publisher_id = id;
                } else {
                    ids.push(id);
                }
                stats.insert(id.to_string(), json!({"log":{},"stats":conn.stats}));
            }
            result.push(json!({"name":path,"socketid":publisher_id,"subscriber":ids,"connections":stats,"log":{}}));
        } else {
            let wire = |connection: &Connection| {
                let mut value = connection.wire();
                if protocol == "srt" {
                    value["stats"] = connection.stats.clone();
                }
                value
            };
            let subscribers: Vec<_> = subscribers.map(|c| wire(c)).collect();
            let subscribers = if subscribers.is_empty() {
                Value::Null
            } else {
                json!(subscribers)
            };
            let name = if protocol == "rtmp" {
                format!("/{path}")
            } else {
                path.to_string()
            };
            result.push(json!({"name":name,"is_proxy":false,"publisher":wire(publisher),"subscriber":subscribers}));
        }
    }
    Ok(Json(json!(result)))
}

async fn rtmp_disconnect(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    transport(&app)?
        .disconnect("rtmp", &query(&request, "path").unwrap_or_default())
        .await?;
    Ok(Json(json!("OK")))
}

async fn srt_disconnect(State(app): State<Arc<App>>) -> JsonResponse {
    transport(&app)?.disconnect("srt", "*").await?;
    Ok(Json(json!("OK")))
}

async fn session_summary(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    session_view(
        &app,
        &query(&request, "collectors").unwrap_or_default(),
        true,
    )
    .await
}

async fn session_active(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    session_view(
        &app,
        &query(&request, "collectors").unwrap_or_default(),
        false,
    )
    .await
}

async fn session_view(app: &App, collectors: &str, summary: bool) -> JsonResponse {
    let mut view = app.media.sessions.view(collectors, summary);
    if app.media.sessions.limits().enabled
        && let Some(transport) = &app.media.transport
    {
        for protocol in ["rtmp", "srt"] {
            if view.get(protocol).is_none() || !transport.enabled(protocol) {
                continue;
            }
            if let Ok(connections) = transport.connections(protocol).await {
                let now = now_secs(std::time::SystemTime::now());
                let mut rx_rate = 0.0;
                let mut tx_rate = 0.0;
                let list: Vec<_> = connections.iter().map(|conn| {
                    let seconds = now.saturating_sub(conn.created).max(1) as f64;
                    let rx = conn.rx as f64 / (128.0 * seconds);
                    let tx = conn.tx as f64 / (128.0 * seconds);
                    rx_rate += rx;
                    tx_rate += tx;
                    json!({"id":conn.id,"reference":conn.path,"created_at":conn.created,"local":"","remote":"",
                        "extra":{"publisher":conn.publisher},"bytes_rx":conn.rx,"bytes_tx":conn.tx,
                        "bandwidth_rx_kbit":rx,"bandwidth_tx_kbit":tx})
                }).collect();
                if summary {
                    view[protocol]["active"]["sessions"] = json!(list.len());
                    view[protocol]["active"]["list"] = json!(list);
                    view[protocol]["active"]["bandwidth_rx_mbit"] = json!(rx_rate / 1024.0);
                    view[protocol]["active"]["bandwidth_tx_mbit"] = json!(tx_rate / 1024.0);
                } else {
                    view[protocol] = json!(list);
                }
            }
        }
    }
    if summary {
        for protocol in ["rtmp", "srt"] {
            if let Some(collector) = view.get_mut(protocol)
                && !app
                    .media
                    .transport
                    .as_ref()
                    .is_some_and(|transport| transport.enabled(protocol))
            {
                collector["active"]["max_sessions"] = json!(0);
                collector["active"]["max_bandwidth_tx_mbit"] = json!(0);
            }
        }
    }
    Ok(Json(view))
}

async fn tokens(
    State(app): State<Arc<App>>,
    Path(user): Path<String>,
    Extension(actor): Extension<crate::auth::Identity>,
    scope: super::identity::Scope,
    data: Result<Json<Vec<TokenRequest>>, axum::extract::rejection::JsonRejection>,
) -> JsonResponse {
    if !actor.administrator()
        && (actor.name() != Some(user.as_str())
            || !actor.allows(&scope.domain, "session", &user, "write"))
    {
        return Err(ApiError::forbidden("access denied"));
    }
    let (record, settings) = super::read_settings(&app).await?;
    let bootstrap = if settings.api.auth.username.is_empty() {
        "$root"
    } else {
        &settings.api.auth.username
    };
    let generation = if bootstrap == user {
        record.generation
    } else {
        Some(
            super::managed_principal(&app, &user)
                .await?
                .ok_or_else(ApiError::not_found)?
                .generation,
        )
    };
    let mut requests = json_body(data)?;
    if requests.len() > 64 {
        return Err(Error::Full.into());
    }
    for request in &mut requests {
        app.media
            .sessions
            .issue(&user, generation.as_deref(), &scope.domain, request)?;
    }
    Ok(Json(json!(requests)))
}

pub async fn widget(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    request: Request,
) -> JsonResponse {
    let domain = query(&request, "domain").unwrap_or_default();
    let entry = app.processes.get(&(domain, id)).await?;
    let job = entry.job();
    let runtime = entry.snapshot();
    let (current, total) = app.media.sessions.counts(&job.config.reference);
    let uptime = if runtime.execution == crate::engine::Execution::Running {
        runtime.launched.map_or(0, |at| at.elapsed().as_secs())
    } else {
        0
    };
    Ok(Json(
        json!({"current_sessions":current,"total_sessions":total,"uptime":uptime}),
    ))
}

async fn aliases(State(app): State<Arc<App>>) -> JsonResponse {
    Ok(Json(json!(app.media.aliases.list().await)))
}
async fn alias_add(
    State(app): State<Arc<App>>,
    data: Result<Json<Rule>, axum::extract::rejection::JsonRejection>,
) -> JsonResponse {
    let rule = json_body(data)?;
    let result = app
        .media
        .aliases
        .edit(|rules| {
            if rules.iter().any(|old| old.pattern == rule.pattern) {
                return Err(Error::Changed);
            }
            rules.push(rule.clone());
            Ok(rule)
        })
        .await
        .map_err(|error| {
            if matches!(error, Error::Changed) {
                ApiError::Http(StatusCode::CONFLICT, "alias already exists")
            } else {
                error.into()
            }
        })?;
    Ok(Json(json!(result)))
}
async fn alias_replace(
    State(app): State<Arc<App>>,
    data: Result<Json<Vec<Rule>>, axum::extract::rejection::JsonRejection>,
) -> JsonResponse {
    let new = json_body(data)?;
    Ok(Json(json!(
        app.media
            .aliases
            .edit(|rules| {
                rules.clone_from(&new);
                Ok(new)
            })
            .await?
    )))
}
async fn alias_get(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    let pattern = alias_pattern(&request)?;
    let result = app
        .media
        .aliases
        .list()
        .await
        .into_iter()
        .find(|rule| rule.pattern == pattern)
        .ok_or_else(ApiError::not_found)?;
    Ok(Json(json!(result)))
}
async fn alias_update(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    let pattern = alias_pattern(&request)?;
    let rule: Rule = serde_json::from_slice(
        &axum::body::to_bytes(request.into_body(), 128 * 1024)
            .await
            .map_err(|_| Error::Invalid)?,
    )
    .map_err(|_| ApiError::bad_request("invalid JSON"))?;
    Ok(Json(json!(
        app.media
            .aliases
            .edit(|rules| {
                let original = rules
                    .iter_mut()
                    .find(|rule| rule.pattern == pattern)
                    .ok_or(Error::Missing)?;
                *original = rule.clone();
                Ok(rule)
            })
            .await?
    )))
}
async fn alias_delete(State(app): State<Arc<App>>, request: Request) -> JsonResponse {
    let pattern = alias_pattern(&request)?;
    app.media
        .aliases
        .edit(|rules| {
            let index = rules
                .iter()
                .position(|rule| rule.pattern == pattern)
                .ok_or(Error::Missing)?;
            rules.remove(index);
            Ok(())
        })
        .await?;
    Ok(Json(json!("OK")))
}

fn alias_pattern(request: &Request) -> Result<String, ApiError> {
    query(request, "pattern")
        .filter(|pattern| !pattern.is_empty())
        .ok_or(ApiError::bad_request("pattern is required"))
}

#[derive(Clone, Copy)]
pub(super) enum PlayoutOperation {
    Status,
    Reopen,
    Switch,
    Keyframe,
    ErrorFrame,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum PlayoutCommand {
    Status,
    Reopen,
    Switch { address: String, delegated: bool },
    Keyframe { png: bool },
    ErrorFrame,
}

impl PlayoutOperation {
    pub(super) async fn command(
        self,
        vars: &BTreeMap<String, String>,
        request: Request,
        delegated: bool,
    ) -> Result<PlayoutCommand, ApiError> {
        if request.method() == axum::http::Method::HEAD
            && matches!(self, Self::Reopen | Self::ErrorFrame)
        {
            return Err(ApiError::Http(
                StatusCode::METHOD_NOT_ALLOWED,
                "Method Not Allowed",
            ));
        }
        Ok(match self {
            Self::Status => PlayoutCommand::Status,
            Self::Reopen => PlayoutCommand::Reopen,
            Self::Switch => {
                let bytes = axum::body::to_bytes(request.into_body(), 2048)
                    .await
                    .map_err(|_| {
                        ApiError::Http(StatusCode::PAYLOAD_TOO_LARGE, "playout source is too long")
                    })?;
                let address = std::str::from_utf8(&bytes)
                    .map_err(|_| ApiError::bad_request("invalid playout source encoding"))?;
                PlayoutCommand::Switch {
                    address: address.to_owned(),
                    delegated,
                }
            }
            Self::Keyframe => PlayoutCommand::Keyframe {
                png: vars.get("name").is_some_and(|name| name.ends_with(".png")),
            },
            Self::ErrorFrame => PlayoutCommand::ErrorFrame,
        })
    }
}

impl PlayoutCommand {
    pub(crate) async fn execute(
        self,
        engine: &crate::engine::Engine,
        entry: &crate::engine::Entry,
        input: &str,
    ) -> Result<Response, ApiError> {
        let control = playout_control(engine, entry, input).await?;
        match self {
            Self::Status => Ok(Json(control.status(input).await?).into_response()),
            Self::Reopen => {
                control.change(input, None).await?;
                Ok((StatusCode::OK, "OK").into_response())
            }
            Self::Switch { address, delegated } => {
                engine.validate_playout_switch(&address, delegated)?;
                control.change(input, Some(&address)).await?;
                Ok(StatusCode::NO_CONTENT.into_response())
            }
            Self::Keyframe { png } => {
                let image = engine.playout_image(&control, input, png).await?;
                Ok((
                    [(
                        header::CONTENT_TYPE,
                        if png { "image/png" } else { "image/jpeg" },
                    )],
                    image,
                )
                    .into_response())
            }
            Self::ErrorFrame => Err(ApiError::Http(
                StatusCode::NOT_IMPLEMENTED,
                "this FFmpeg playout interface does not support error-frame encoding",
            )),
        }
    }
}

async fn playout_control(
    engine: &crate::engine::Engine,
    entry: &crate::engine::Entry,
    input: &str,
) -> Result<Arc<crate::engine::playout::Playout>, ApiError> {
    if !engine.playout_enabled()
        || !entry
            .job()
            .config
            .inputs
            .iter()
            .any(|item| item.id == input)
    {
        return Err(ApiError::not_found());
    }
    if !engine.playout_available().await {
        return Err(ApiError::Http(
            StatusCode::NOT_IMPLEMENTED,
            "playout requires Castvane FFmpeg with live playout support",
        ));
    }
    Ok(engine.playout(entry, input).await?)
}

pub(super) async fn playout_status(
    app: &App,
    entry: &crate::engine::Entry,
    input: &str,
) -> JsonResponse {
    let control = playout_control(&app.processes, entry, input).await?;
    Ok(Json(control.status(input).await?))
}

async fn playout(
    State(app): State<Arc<App>>,
    Path(vars): Path<BTreeMap<String, String>>,
    Extension(operation): Extension<PlayoutOperation>,
    Extension(actor): Extension<crate::auth::Identity>,
    request: Request,
) -> Result<Response, ApiError> {
    let key = (
        query(&request, "domain").unwrap_or_default(),
        vars.get("id").cloned().ok_or(Error::Missing)?,
    );
    let entry = app.processes.get(&key).await?;
    let input = vars.get("input").ok_or(Error::Missing)?;
    operation
        .command(&vars, request, !actor.administrator())
        .await?
        .execute(&app.processes, &entry, input)
        .await
}
