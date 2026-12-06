pub(super) mod iam;

use openraft::rt::WatchReceiver;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::{BytesRejection, JsonRejection, QueryRejection},
    },
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::identity::Scope;
use super::{ApiError, identity, media};
use crate::{
    App,
    auth::Identity,
    cluster::{
        Cluster, Failure, PlacementFeature, diagnostics,
        model::{Action, Collection, Job, Node, Requirements},
    },
};

type Reply = Result<Json<Value>, ApiError>;
type StateArg = State<Arc<App>>;
type Actor = Extension<Identity>;

pub fn routes() -> Router<Arc<App>> {
    Router::new().nest(
        "/cluster",
        Router::new()
            .route("/", get(about))
            .route("/healthy", get(health))
            .route("/events", post(super::operations::cluster_log_events))
            .route("/events/log", post(super::operations::cluster_log_events))
            .route(
                "/events/process",
                post(super::operations::cluster_process_events),
            )
            .route("/snapshot", get(snapshot))
            .route("/reallocation", put(relocate))
            .route("/reallocation/cancel", put(cancel_relocation))
            .route("/node", get(nodes))
            .route("/node/{id}", get(node).post(enroll))
            .route("/node/{id}/resources", get(node_resources))
            .route("/node/{id}/version", get(node_version))
            .route("/node/{id}/files", get(node_media))
            .route("/node/{id}/process", get(node_processes))
            .route("/fs/{storage}", get(cluster_files))
            .route(
                "/node/{id}/fs",
                put(node_file_operation).layer(DefaultBodyLimit::max(
                    crate::cluster::files::OPERATION_BODY_LIMIT,
                )),
            )
            .route("/node/{id}/fs/{storage}", get(node_files))
            .route(
                "/node/{id}/fs/{storage}/{*path}",
                get(node_file)
                    .head(node_file)
                    .put(node_file)
                    .delete(node_file),
            )
            .route("/node/{id}/state", get(node_state).put(set_node_state))
            .route("/iam/user", get(iam::users).post(iam::user_add))
            .route(
                "/iam/user/{name}",
                get(iam::user_get)
                    .put(iam::user_update)
                    .delete(iam::user_remove),
            )
            .route("/iam/user/{name}/policy", put(iam::user_policies))
            .route("/iam/policies", get(iam::policy_list))
            .route("/iam/user/{name}/revoke", put(iam::user_revoke))
            .route("/iam/reload", put(iam::iam_reload))
            .route("/db/process", get(stored_processes))
            .route("/db/process/{id}", get(stored_process))
            .route("/db/map/process", get(process_map))
            .route("/db/map/reallocate", get(relocation_map))
            .route("/db/node", get(stored_nodes))
            .route("/db/user", get(iam::stored_users))
            .route("/db/user/{name}", get(iam::stored_user))
            .route("/db/policies", get(iam::stored_policies))
            .route("/zone", get(zones).post(zone_add))
            .route("/zone/{id}", get(zone).put(zone_update).delete(zone_delete))
            .route(
                "/alias",
                get(aliases).put(aliases_replace).post(aliases_add),
            )
            .route(
                "/alias/rule",
                get(alias_get).put(alias_update).delete(alias_delete),
            )
            .route("/membership", put(voters))
            .route("/transfer/{id}", put(transfer_leadership))
            .route("/leave", put(leave).layer(DefaultBodyLimit::max(1024)))
            .route("/tls/reload", put(reload_tls))
            .route("/db/kv", get(kv_list))
            .route("/db/kv/{key}", get(kv_get).put(kv_put).delete(kv_delete))
            .route("/db/locks", get(locks))
            .route("/db/locks/{key}", put(lock).delete(unlock))
            .route("/process", get(process_list).post(process_add))
            .route(
                "/process/{id}",
                get(process_get).put(process_update).delete(process_remove),
            )
            .route("/process/{id}/config", get(process_config))
            .route("/process/{id}/command", put(process_command))
            .route("/process/{id}/metadata", get(process_metadata))
            .route(
                "/process/{id}/metadata/{key}",
                get(process_metadata_get).put(process_metadata_put),
            )
            .route("/process/{id}/report", get(process_report))
            .route("/process/{id}/probe", get(process_probe))
            .route("/process/probe", axum::routing::post(probe_configuration))
            .route("/process/{id}/playback", get(playback))
            .route(
                "/process/{id}/playout/{input}/status",
                get(playout).layer(Extension(media::PlayoutOperation::Status)),
            )
            .route(
                "/process/{id}/playout/{input}/keyframe/{*name}",
                get(playout).layer(Extension(media::PlayoutOperation::Keyframe)),
            )
            .route(
                "/process/{id}/playout/{input}/reopen",
                get(playout).layer(Extension(media::PlayoutOperation::Reopen)),
            )
            .route(
                "/process/{id}/playout/{input}/stream",
                put(playout).layer(Extension(media::PlayoutOperation::Switch)),
            )
            .route(
                "/process/{id}/playout/{input}/errorframe/encode",
                get(playout).layer(Extension(media::PlayoutOperation::ErrorFrame)),
            )
            .route(
                "/process/{id}/playout/{input}/errorframe/{*name}",
                put(playout)
                    .post(playout)
                    .layer(Extension(media::PlayoutOperation::ErrorFrame)),
            )
            .route("/process/{id}/state", get(process_state))
            .route("/deployments", get(deployments)),
    )
}

impl From<Failure> for ApiError {
    fn from(error: Failure) -> Self {
        match error {
            Failure::Invalid => Self::bad_request("invalid cluster operation"),
            Failure::Missing => Self::not_found(),
            Failure::Conflict => Self::Http(
                StatusCode::CONFLICT,
                "cluster revision or resource conflict",
            ),
            Failure::EnrollmentExpired => {
                Self::Http(StatusCode::CONFLICT, "cluster enrollment window expired")
            }
            Failure::PlacementUpgrade => Self::Http(
                StatusCode::CONFLICT,
                "all cluster members must be reachable and support placement groups",
            ),
            Failure::RelocationUpgrade => Self::Http(
                StatusCode::CONFLICT,
                "all cluster members must be reachable and support relocation cancellation",
            ),
            Failure::GpuSessionsUpgrade => Self::Http(
                StatusCode::CONFLICT,
                "all cluster members must be reachable and support GPU session reservations",
            ),
            Failure::ProcessReferencesUpgrade => Self::Http(
                StatusCode::CONFLICT,
                "all cluster members must be reachable and support cluster process references",
            ),
            Failure::ZoneRoutingUpgrade => Self::Http(
                StatusCode::CONFLICT,
                "all cluster members must be reachable and support automatic zone routing",
            ),
            Failure::PublicTlsUpgrade => Self::Http(
                StatusCode::CONFLICT,
                "all cluster members must support coordinated public TLS",
            ),
            Failure::InvalidReferences => {
                Self::bad_request("invalid process reference graph or shared output")
            }
            Failure::Full => {
                Self::Http(StatusCode::INSUFFICIENT_STORAGE, "cluster capacity reached")
            }
            Failure::Unavailable => Self::Http(
                StatusCode::SERVICE_UNAVAILABLE,
                "contact the cluster leader with an available quorum",
            ),
            Failure::Uncertain => Self::Http(
                StatusCode::SERVICE_UNAVAILABLE,
                "cluster operation outcome uncertain, read the current state before retrying",
            ),
        }
    }
}

fn enabled(app: &App) -> Result<&Cluster, ApiError> {
    app.cluster.as_deref().ok_or_else(ApiError::not_found)
}

fn authorized<'a>(app: &'a App, actor: &Identity) -> Result<&'a Cluster, ApiError> {
    let cluster = enabled(app)?;
    if !actor.administrator() {
        return Err(ApiError::forbidden(
            "cluster administration requires an administrator",
        ));
    }
    Ok(cluster)
}

fn body<T>(data: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    data.map(|Json(value)| value)
        .map_err(|_| ApiError::bad_request("invalid cluster JSON"))
}

fn query<T>(data: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    data.map(|Query(value)| value)
        .map_err(|_| ApiError::bad_request("invalid cluster query"))
}

async fn about(State(app): StateArg, Extension(actor): Actor) -> Reply {
    Ok(Json(authorized(&app, &actor)?.about()))
}

async fn health(State(app): StateArg, Extension(actor): Actor) -> Reply {
    Ok(Json(json!(
        authorized(&app, &actor)?.quorum().await.is_ok()
    )))
}

async fn nodes(State(app): StateArg, Extension(actor): Actor) -> Reply {
    Ok(Json(authorized(&app, &actor)?.about()["nodes"].clone()))
}

async fn node(State(app): StateArg, Extension(actor): Actor, Path(id): Path<u64>) -> Reply {
    let info = authorized(&app, &actor)?.about();
    let id = id.to_string();
    let result = info["nodes"]
        .as_array()
        .and_then(|nodes| nodes.iter().find(|node| node["id"] == id));
    result.cloned().map(Json).ok_or_else(ApiError::not_found)
}

async fn enroll(State(app): StateArg, Extension(actor): Actor, Path(id): Path<u64>) -> Reply {
    authorized(&app, &actor)?.enroll(id).await?;
    Ok(Json(json!("OK")))
}

async fn node_resources(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<u64>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    if cluster
        .raft
        .metrics()
        .borrow_watched()
        .membership_config
        .get_node(&id)
        .is_none()
    {
        return Err(Failure::Missing.into());
    }
    let report = cluster.report(id).await.ok_or(ApiError::Http(
        StatusCode::SERVICE_UNAVAILABLE,
        "node resource telemetry is unavailable",
    ))?;
    let capacity = report.observation.capacity;
    Ok(Json(json!({"observed_ms":report.observed_ms,"capacity":{
        "cpu":capacity.cpu,"memory":capacity.memory,"processes":capacity.processes,
        "gpu_memory":capacity.gpu_memory,"gpu_sessions":capacity.gpu_sessions
    }})))
}

async fn node_version(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let id = id.parse().map_err(|_| Failure::Invalid)?;
    Ok(Json(
        cluster.diagnostics(id, diagnostics::Query::Version).await?,
    ))
}

async fn node_media(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let id = id.parse().map_err(|_| Failure::Invalid)?;
    Ok(Json(
        cluster.diagnostics(id, diagnostics::Query::Files).await?,
    ))
}

async fn node_processes(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
    uri: Uri,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let id = id.parse().map_err(|_| Failure::Invalid)?;
    let query = uri.query().map(str::to_owned);
    Ok(Json(
        cluster
            .diagnostics(id, diagnostics::Query::Processes { query })
            .await?,
    ))
}

async fn cluster_files(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(storage): Path<String>,
    uri: Uri,
) -> Result<impl IntoResponse, ApiError> {
    let cluster = authorized(&app, &actor)?;
    let (files, unavailable) = cluster
        .storage_files(storage, uri.query().map(str::to_owned))
        .await?;
    Ok((
        [("x-castvane-unavailable-nodes", unavailable.to_string())],
        Json(files),
    ))
}

async fn voters(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<BTreeSet<u64>>, JsonRejection>,
) -> Reply {
    authorized(&app, &actor)?.voters(body(data)?).await?;
    Ok(Json(json!("OK")))
}

async fn transfer_leadership(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let target = id.parse().map_err(|_| Failure::Invalid)?;
    cluster.transfer_leadership(target).await?;
    Ok(Json(json!("OK")))
}

#[derive(Deserialize)]
struct LeaveMember {
    id: Option<String>,
}

async fn leave(
    State(app): StateArg,
    Extension(actor): Actor,
    input: Result<Bytes, BytesRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let input = input.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::Http(
                StatusCode::PAYLOAD_TOO_LARGE,
                "membership request exceeds 1 KiB",
            )
        } else {
            ApiError::bad_request("invalid membership request")
        }
    })?;
    let target = if input.is_empty() {
        cluster.id
    } else {
        let data: LeaveMember = serde_json::from_slice(&input)
            .map_err(|_| ApiError::bad_request("invalid membership request"))?;
        data.id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::parse)
            .transpose()
            .map_err(|_| Failure::Invalid)?
            .unwrap_or(cluster.id)
    };
    cluster.remove_member(target).await?;
    Ok(Json(json!("OK")))
}

async fn reload_tls(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let cluster = authorized(&app, &actor)?;
    cluster.reload_transport().await.map_err(|_| {
        ApiError::Http(
            StatusCode::CONFLICT,
            "cluster TLS configuration was rejected",
        )
    })?;
    app.ops.emit("cluster", "tls_reload", "", "");
    Ok(Json(json!("OK")))
}

async fn node_state(State(app): StateArg, Extension(actor): Actor, Path(id): Path<u64>) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let mut node = cluster.node_state(id).await?;
    node["state"] = json!(legacy_node_state(
        node["draining"] == true,
        node["disabled"] == true
    ));
    Ok(Json(node))
}

fn legacy_node_state(draining: bool, disabled: bool) -> &'static str {
    if disabled {
        "offline"
    } else if draining {
        "maintenance"
    } else {
        "online"
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum NodeChange {
    Legacy { state: String },
    Flags { draining: bool, disabled: bool },
    Placement { failure_domain: Value },
}

async fn set_node_state(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<u64>,
    data: Result<Json<NodeChange>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    match body(data)? {
        NodeChange::Legacy { state } => match state.as_str() {
            "online" => cluster.set_node_state(id, false, false).await?,
            "maintenance" => cluster.set_node_state(id, true, false).await?,
            "leave" => cluster.remove_member(id).await?,
            _ => return Err(Failure::Invalid.into()),
        },
        NodeChange::Flags { draining, disabled } => {
            cluster.set_node_state(id, draining, disabled).await?
        }
        NodeChange::Placement { failure_domain } => {
            let label = match failure_domain {
                Value::Null => None,
                Value::String(label) => Some(label),
                _ => return Err(Failure::Invalid.into()),
            };
            cluster.set_failure_domain(id, label).await?;
        }
    }
    Ok(Json(json!("OK")))
}

#[derive(Deserialize)]
struct WriteValue {
    value: Value,
    expected: Option<u64>,
}
#[derive(Deserialize)]
struct Revision {
    expected: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoreFormat {
    #[default]
    Native,
    Legacy,
}

#[derive(Deserialize)]
struct StoreQuery {
    #[serde(default)]
    format: StoreFormat,
}

async fn kv_list(
    State(app): StateArg,
    Extension(actor): Actor,
    format: Result<Query<StoreQuery>, QueryRejection>,
) -> Reply {
    let format = query(format)?.format;
    let state = authorized(&app, &actor)?.committed().await?;
    if matches!(format, StoreFormat::Legacy) {
        let records = state.records(Collection::Kv).map(|(key, record)| {
            let value = match &record.value {
                Value::String(value) => value.clone(),
                value => value.to_string(),
            };
            // The replicated KV record stores a log revision without a wall-clock timestamp.
            (
                key.clone(),
                json!({"value":value,"updated_at":"0001-01-01T00:00:00Z"}),
            )
        });
        return Ok(Json(Value::Object(records.collect())));
    }
    Ok(Json(json!(
        state
            .records(Collection::Kv)
            .collect::<std::collections::BTreeMap<_, _>>()
    )))
}

async fn kv_get(State(app): StateArg, Extension(actor): Actor, Path(key): Path<String>) -> Reply {
    let state = authorized(&app, &actor)?.committed().await?;
    Ok(Json(json!(
        state.get(Collection::Kv, &key).ok_or(Failure::Missing)?
    )))
}

async fn kv_put(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(key): Path<String>,
    data: Result<Json<WriteValue>, JsonRejection>,
) -> Reply {
    let input = body(data)?;
    let revision = authorized(&app, &actor)?
        .write(Action::Put {
            collection: Collection::Kv,
            key,
            value: input.value,
            expected: input.expected,
        })
        .await?;
    Ok(Json(json!({"revision":revision})))
}

async fn kv_delete(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(key): Path<String>,
    rev: Result<Query<Revision>, QueryRejection>,
) -> Reply {
    let rev = query(rev)?;
    authorized(&app, &actor)?
        .write(Action::Delete {
            collection: Collection::Kv,
            key,
            expected: rev.expected,
        })
        .await?;
    Ok(Json(json!("OK")))
}

async fn locks(
    State(app): StateArg,
    Extension(actor): Actor,
    format: Result<Query<StoreQuery>, QueryRejection>,
) -> Reply {
    let format = query(format)?.format;
    let state = authorized(&app, &actor)?.committed().await?;
    let now = millis();
    let active = state
        .locks
        .into_iter()
        .filter(|(_, lease)| lease.expires_ms > now);
    if matches!(format, StoreFormat::Legacy) {
        let locks = active.map(|(name, lease)| {
            let valid_until = time::OffsetDateTime::from_unix_timestamp_nanos(
                i128::from(lease.expires_ms) * 1_000_000,
            )
            .ok()
            .and_then(|expiry| {
                expiry
                    .format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .ok_or(ApiError::Internal("cluster lock expiry"))?;
            Ok(json!({"name":name,"valid_until":valid_until}))
        });
        return Ok(Json(Value::Array(locks.collect::<Result<_, ApiError>>()?)));
    }
    Ok(Json(json!(
        active.collect::<std::collections::BTreeMap<_, _>>()
    )))
}

pub(crate) fn millis() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

#[derive(Deserialize)]
struct LockChange {
    owner: u64,
    token: Option<u64>,
    ttl_ms: u64,
}
#[derive(Deserialize)]
struct Unlock {
    owner: u64,
    token: u64,
}

async fn lock(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(key): Path<String>,
    data: Result<Json<LockChange>, JsonRejection>,
) -> Reply {
    let input = body(data)?;
    let now_ms = millis();
    let expires_ms = now_ms.saturating_add(input.ttl_ms);
    let token = authorized(&app, &actor)?
        .write(Action::Lock {
            key,
            owner: input.owner,
            token: input.token,
            now_ms,
            expires_ms,
        })
        .await?;
    Ok(Json(json!({"token":token,"expires_ms":expires_ms})))
}

async fn unlock(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(key): Path<String>,
    input: Result<Query<Unlock>, QueryRejection>,
) -> Reply {
    let input = query(input)?;
    authorized(&app, &actor)?
        .write(Action::Unlock {
            key,
            owner: input.owner,
            token: input.token,
        })
        .await?;
    Ok(Json(json!("OK")))
}

fn stored_process_view(job: Job) -> Result<Value, ApiError> {
    let dto: super::process_dto::Configuration = serde_json::from_value(job.config.clone())?;
    let (config, _) = dto.into_config();
    let mut state =
        super::process_dto::state(&config, job.desired, &crate::engine::Runtime::default());
    // This view describes committed desired state. The runtime view comes
    // from the assigned worker via /cluster/process/{id}/state.
    state["exec"] = json!(if job.desired { "deploying" } else { "finished" });
    let report = super::process_dto::report(
        &crate::engine::Run {
            created: job.created_at,
            ..Default::default()
        },
        &[],
        &config.limits,
    );
    let mut view = json!({
        "id":config.id,"owner":config.owner,"domain":config.domain,"type":"ffmpeg",
        "reference":config.reference,"core_id":"","created_at":job.created_at,"updated_at":job.updated_at,
        "config":job.config,"state":state,"report":report
    });
    if !job.metadata.is_empty() {
        view["metadata"] = json!(job.metadata);
    }
    Ok(view)
}

async fn stored_processes(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let state = enabled(&app)?.authenticated_state().await?;
    let mut result = Vec::new();
    for (id, record) in state.records(Collection::Process) {
        let domain = record.value["config"]["domain"]
            .as_str()
            .unwrap_or_default();
        if actor.allows(domain, "process", id, "read") {
            result.push(stored_process_view(serde_json::from_value(
                record.value.clone(),
            )?)?);
        }
    }
    Ok(Json(json!(result)))
}

async fn stored_process(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
    scope: Scope,
) -> Reply {
    if !actor.allows(&scope.domain, "process", &id, "read") {
        return Err(ApiError::forbidden("access denied"));
    }
    let state = enabled(&app)?.authenticated_state().await?;
    let record = state
        .get(Collection::Process, &id)
        .filter(|record| {
            record.value["config"]["domain"]
                .as_str()
                .unwrap_or_default()
                == scope.domain
        })
        .ok_or(Failure::Missing)?;
    Ok(Json(stored_process_view(serde_json::from_value(
        record.value.clone(),
    )?)?))
}

async fn process_map(State(app): StateArg, Extension(actor): Actor) -> Reply {
    assignment_map(authorized(&app, &actor)?, false).await
}

async fn relocation_map(State(app): StateArg, Extension(actor): Actor) -> Reply {
    assignment_map(authorized(&app, &actor)?, true).await
}

async fn assignment_map(cluster: &Cluster, pending: bool) -> Reply {
    let state = cluster.authenticated_state().await?;
    let mut entries = std::collections::BTreeMap::new();
    for (id, record) in state.records(Collection::Process) {
        let job: Job = serde_json::from_value(record.value.clone())?;
        let domain = job.config["domain"].as_str().unwrap_or_default();
        if let Some(node) = job.assignment.and_then(|assignment| {
            if pending {
                assignment.relocate_to
            } else {
                Some(assignment.node)
            }
        }) {
            entries.insert(format!("{id}@{domain}"), node.to_string());
        }
    }
    Ok(Json(json!(entries)))
}

async fn stored_nodes(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let state = authorized(&app, &actor)?.authenticated_state().await?;
    let entries: Result<Vec<_>, ApiError> = state
        .records(Collection::Node)
        .map(|(id, record)| {
            let node: Node = serde_json::from_value(record.value.clone())?;
            let status = legacy_node_state(node.draining, node.disabled);
            let updated_at = if node.updated_at == 0 {
                "0001-01-01T00:00:00Z".into()
            } else {
                time::OffsetDateTime::from_unix_timestamp(node.updated_at)
                    .ok()
                    .and_then(|date| {
                        date.format(&time::format_description::well_known::Rfc3339)
                            .ok()
                    })
                    .ok_or(Failure::Invalid)?
            };
            Ok(json!({"id":id,"state":status,"updated_at":updated_at}))
        })
        .collect();
    Ok(Json(json!(entries?)))
}

async fn process_list(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let state = authorized(&app, &actor)?.committed().await?;
    Ok(Json(json!(
        state
            .records(Collection::Process)
            .map(|(id, record)| json!({
                "id":id,"config":record.value["config"],"metadata":record.value["metadata"],
                "desired":record.value["desired"],"assignment":record.value["assignment"]
            }))
            .collect::<Vec<_>>()
    )))
}

async fn find_job(cluster: &Cluster, key: &str) -> Result<(u64, Job), ApiError> {
    let state = cluster.committed().await?;
    let record = state
        .get(Collection::Process, key)
        .ok_or(Failure::Missing)?;
    Ok((
        record.revision,
        serde_json::from_value(record.value.clone())?,
    ))
}

async fn process_get(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let (_, job) = find_job(authorized(&app, &actor)?, &id).await?;
    let mut result = json!({"id":id,"config":job.config,"metadata":job.metadata,"desired":job.desired,"assignment":job.assignment,"placement":job.requirements});
    if !job.shared_outputs.is_empty() {
        result["shared_outputs"] = json!(job.shared_outputs);
    }
    Ok(Json(result))
}

async fn process_config(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let (_, job) = find_job(authorized(&app, &actor)?, &id).await?;
    Ok(Json(job.config))
}

async fn save_job(cluster: &Cluster, key: String, job: Job, expected: u64) -> Reply {
    let config = job.config.clone();
    cluster.write(job_update(key, job, expected, false)).await?;
    Ok(Json(config))
}

async fn configure_job(cluster: &Cluster, key: String, job: Job, expected: u64) -> Reply {
    if !job.requirements.groups_valid() {
        return Err(ApiError::bad_request("invalid placement group"));
    }
    if !job.requirements.gpu_sessions_valid() {
        return Err(ApiError::bad_request("invalid GPU session reservations"));
    }
    let mut features = Vec::new();
    if job.requirements.has_groups() {
        features.push(PlacementFeature::Groups);
    }
    if !job.requirements.capacity.gpu_sessions.is_empty() {
        features.push(PlacementFeature::GpuSessions);
    }
    let has_references = job.has_cluster_references();
    if has_references {
        features.push(PlacementFeature::ProcessReferences);
    }
    if !features.is_empty() {
        let config = job.config.clone();
        let action = job_update(key, job, expected, has_references);
        cluster.write_placement(action, &features).await?;
        Ok(Json(config))
    } else {
        save_job(cluster, key, job, expected).await
    }
}

fn job_update(key: String, mut job: Job, expected: u64, validate_references: bool) -> Action {
    job.updated_at = crate::engine::unix_now();
    if expected == 0 {
        job.created_at = job.updated_at;
    }
    if validate_references {
        return Action::ConfigureReferences {
            key,
            value: json!(job),
            expected,
        };
    }
    Action::Put {
        collection: Collection::Process,
        key,
        value: json!(job),
        expected: Some(expected),
    }
}

async fn process_add(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<Value>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let config = body(data)?;
    let id = config["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128 && !id.contains('/'))
        .ok_or(Failure::Invalid)?
        .to_string();
    let mut requirements: Requirements = config
        .get("placement")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| Failure::Invalid)?
        .unwrap_or_default();
    let shared_outputs = config
        .get("shared_outputs")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| Failure::InvalidReferences)?
        .unwrap_or_default();
    let config = normalize(config)?;
    reserve_config(&config, &mut requirements);
    let desired = config["autostart"].as_bool().unwrap_or(false);
    let job = Job {
        config,
        shared_outputs,
        requirements,
        desired,
        metadata: Default::default(),
        assignment: None,
        epoch: 0,
        created_at: 0,
        updated_at: 0,
    };
    configure_job(cluster, id, job, 0).await
}

async fn process_update(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
    data: Result<Json<Value>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let input = body(data)?;
    let fields = input.as_object().ok_or(Failure::Invalid)?;
    let (revision, mut job) = find_job(cluster, &id).await?;
    if fields.get("id").is_some_and(|value| value != &id) {
        return Err(Failure::Invalid.into());
    }
    if let Some(value) = fields.get("placement") {
        job.requirements =
            serde_json::from_value::<Requirements>(value.clone()).map_err(|_| Failure::Invalid)?;
    }
    if let Some(value) = fields.get("shared_outputs") {
        job.shared_outputs =
            serde_json::from_value(value.clone()).map_err(|_| Failure::InvalidReferences)?;
    }
    let old = job.config.as_object_mut().ok_or(Failure::Invalid)?;
    old.extend(fields.clone());
    job.config = normalize(job.config)?;
    reserve_config(&job.config, &mut job.requirements);
    configure_job(cluster, id, job, revision).await
}

async fn process_remove(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    authorized(&app, &actor)?
        .write(Action::Delete {
            collection: Collection::Process,
            key: id,
            expected: None,
        })
        .await?;
    Ok(Json(json!("OK")))
}

#[derive(Deserialize)]
struct ProcessCommand {
    command: String,
}

async fn process_command(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
    data: Result<Json<ProcessCommand>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (revision, mut job) = find_job(cluster, &id).await?;
    job.desired = match body(data)?.command.as_str() {
        "start" => true,
        "stop" => false,
        "restart" | "reload" => {
            job.config["castvane_restart_revision"] = json!(revision);
            true
        }
        _ => return Err(Failure::Invalid.into()),
    };
    let _ = save_job(cluster, id, job, revision).await?;
    Ok(Json(json!("OK")))
}

async fn process_metadata(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let (_, job) = find_job(authorized(&app, &actor)?, &id).await?;
    Ok(Json(json!(job.metadata)))
}

async fn process_metadata_get(
    State(app): StateArg,
    Extension(actor): Actor,
    Path((id, key)): Path<(String, String)>,
) -> Reply {
    let (_, mut job) = find_job(authorized(&app, &actor)?, &id).await?;
    job.metadata
        .remove(&key)
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn process_metadata_put(
    State(app): StateArg,
    Extension(actor): Actor,
    Path((id, key)): Path<(String, String)>,
    data: Result<Json<Value>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (revision, mut job) = find_job(cluster, &id).await?;
    let value = body(data)?;
    job.metadata.insert(key, value.clone());
    let _ = save_job(cluster, id, job, revision).await?;
    Ok(Json(value))
}

async fn deployments(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let state = authorized(&app, &actor)?.committed().await?;
    Ok(Json(json!(
        state
            .records(Collection::Process)
            .map(|(id, record)| json!({
                "id":id,"desired":record.value["desired"],"assignment":record.value["assignment"]
            }))
            .collect::<Vec<_>>()
    )))
}

fn reserve_config(config: &Value, requirements: &mut Requirements) {
    let cpu = config["limits"]["cpu_usage"].as_f64().unwrap_or(0.0);
    let memory = config["limits"]["memory_mbytes"].as_u64().unwrap_or(0);
    requirements.capacity.cpu = requirements.capacity.cpu.max((cpu * 10.0).ceil() as u64);
    requirements.capacity.memory = requirements
        .capacity
        .memory
        .max(memory.saturating_mul(1024 * 1024));
    requirements.capacity.processes = 1;
}

fn normalize(value: Value) -> Result<Value, ApiError> {
    let dto = super::process_dto::Configuration::from_patch(None, value, "$cluster", false)
        .map_err(|_| Failure::Invalid)?;
    let serialized = serde_json::to_value(&dto)?;
    let config = dto.into_config().0;
    if config.inputs.is_empty() || config.outputs.is_empty() || config.id.is_empty() {
        return Err(Failure::Invalid.into());
    }
    Ok(serialized)
}

async fn snapshot(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let cluster = authorized(&app, &actor)?;
    cluster.quorum().await?;
    let metrics = cluster.raft.metrics();
    let metrics = metrics.borrow_watched();
    Ok(Json(
        json!({"snapshot_index":metrics.snapshot.map(|log|log.index),"applied_index":metrics.last_applied.map(|log|log.index)}),
    ))
}

async fn process_state(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (_, job) = find_job(cluster, &id).await?;
    let report = if let Some(assigned) = &job.assignment {
        cluster
            .report(assigned.node)
            .await
            .and_then(|mut report| report.runtime.remove(&id))
            .filter(|report| report.epoch == assigned.epoch)
    } else {
        None
    };
    Ok(Json(json!({
        "order": if job.desired {"start"} else {"stop"},
        "exec":report.as_ref().map(|runtime|runtime.state.as_str()),
        "progress":report.as_ref().map(|runtime|json!({"frame":runtime.frame})),
        "assignment":job.assignment,
        "placement":if report.is_some() {"observed"} else if job.assignment.is_some() {"assigned"} else if job.desired {"pending"} else {"unassigned"}
    })))
}

#[derive(Deserialize)]
struct Relocation {
    id: String,
    node: Option<u64>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelocationCancellation {
    id: String,
    revision: u64,
    epoch: u64,
}

async fn cancel_relocation(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<RelocationCancellation>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let update = body(data)?;
    if !crate::cluster::model::valid_key(&update.id) || update.revision == 0 || update.epoch == 0 {
        return Err(Failure::Invalid.into());
    }
    cluster
        .cancel_relocation(update.id, update.revision, update.epoch)
        .await?;
    Ok(Json(json!("OK")))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RelocationRequest {
    Native(Relocation),
    Legacy(Vec<LegacyRelocation>),
}

#[derive(Deserialize)]
struct LegacyRelocation {
    target_node_id: String,
    process_ids: Vec<LegacyProcessId>,
}

#[derive(Deserialize)]
struct LegacyProcessId {
    id: String,
    #[serde(default)]
    domain: String,
}

async fn relocate(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<RelocationRequest>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let relocation = match body(data)? {
        RelocationRequest::Native(relocation) => relocation,
        RelocationRequest::Legacy(groups) => return relocate_legacy(cluster, groups).await,
    };
    if relocation
        .node
        .is_some_and(|node| !cluster.peers.contains_key(&node))
    {
        return Err(Failure::Invalid.into());
    }
    let state = cluster.committed().await?;
    let record = state
        .get(Collection::Process, &relocation.id)
        .ok_or(Failure::Missing)?;
    let mut job: Job = serde_json::from_value(record.value.clone())?;
    let configured_node = job.requirements.node;
    job.requirements.node = relocation.node;
    if relocation.dry_run {
        let eligible_nodes = cluster
            .relocation_candidates(&state, &relocation.id, &job)
            .await;
        return Ok(Json(json!({
            "id":relocation.id,
            "requested_node":relocation.node,
            "configured_node":configured_node,
            "current_node":job.assignment.as_ref().map(|assignment|assignment.node),
            "current_epoch":job.assignment.as_ref().map(|assignment|assignment.epoch),
            "pending_destination":job.assignment.as_ref().and_then(|assignment| {
                configured_node.filter(|&node| node != assignment.node).or(assignment.relocate_to)
            }),
            "desired":job.desired,
            "revision":record.revision,
            "eligible_nodes":eligible_nodes
        })));
    }
    if relocation
        .node
        .is_some_and(|node| !state.relocation_zone_allows(&job, node))
    {
        return Err(Failure::Conflict.into());
    }
    let _ = save_job(cluster, relocation.id, job, record.revision).await?;
    Ok(Json(json!("OK")))
}

async fn relocate_legacy(cluster: &Cluster, groups: Vec<LegacyRelocation>) -> Reply {
    const MAX_RELOCATIONS: usize = 32;
    if groups.len() > MAX_RELOCATIONS
        || groups
            .iter()
            .map(|group| group.process_ids.len())
            .sum::<usize>()
            > MAX_RELOCATIONS
    {
        return Err(ApiError::bad_request(
            "relocation supports up to 32 entries",
        ));
    }
    let mut requests = BTreeMap::new();
    for group in groups {
        let target = if group.target_node_id.is_empty() {
            None
        } else {
            let id = group.target_node_id.parse().map_err(|_| Failure::Invalid)?;
            if !cluster.peers.contains_key(&id) {
                return Err(Failure::Invalid.into());
            }
            Some(id)
        };
        for process in group.process_ids {
            let domain = if process.domain == "$none" {
                String::new()
            } else {
                process.domain
            };
            requests.insert((process.id, domain), target);
        }
    }
    let state = cluster.committed().await?;
    let mut changes = Vec::with_capacity(requests.len());
    for ((id, domain), mut target) in requests {
        let record = state
            .get(Collection::Process, &id)
            .ok_or(Failure::Missing)?;
        let mut job: Job = serde_json::from_value(record.value.clone())?;
        let actual_domain = job.config["domain"].as_str().unwrap_or_default();
        if actual_domain != domain && !(domain.is_empty() && actual_domain == "$none") {
            return Err(Failure::Missing.into());
        }
        if target.is_none()
            && let Some(source) = job.assignment.as_ref().map(|lease| lease.node)
        {
            let previous = job.requirements.node.take();
            let candidates = cluster.relocation_candidates(&state, &id, &job).await;
            target = Some(
                candidates
                    .into_iter()
                    .find(|candidate| *candidate != source)
                    .ok_or(Failure::Conflict)?,
            );
            job.requirements.node = previous;
        }
        if job.requirements.node != target {
            if target.is_some_and(|node| !state.relocation_zone_allows(&job, node)) {
                return Err(Failure::Conflict.into());
            }
            job.requirements.node = target;
            changes.push(job_update(id, job, record.revision, false));
        }
    }
    cluster.write_batch(changes).await?;
    Ok(Json(json!("OK")))
}

#[derive(Deserialize)]
struct ZoneWrite {
    #[serde(default)]
    id: String,
    #[serde(default)]
    limits: crate::zone::Resources,
}

async fn zones(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let state = authorized(&app, &actor)?.committed().await?;
    let result: Vec<_> = state
        .records(Collection::Zone)
        .map(|(_, record)| &record.value)
        .collect();
    Ok(Json(json!(result)))
}

async fn zone(State(app): StateArg, Extension(actor): Actor, Path(id): Path<String>) -> Reply {
    let state = authorized(&app, &actor)?.committed().await?;
    Ok(Json(
        state
            .get(Collection::Zone, &id)
            .ok_or(Failure::Missing)?
            .value
            .clone(),
    ))
}

async fn zone_add(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<ZoneWrite>, JsonRejection>,
) -> Reply {
    let input = body(data)?;
    zone_write(authorized(&app, &actor)?, input.id.clone(), input, 0).await
}

async fn zone_update(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
    data: Result<Json<ZoneWrite>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let state = cluster.committed().await?;
    let revision = state
        .get(Collection::Zone, &id)
        .ok_or(Failure::Missing)?
        .revision;
    zone_write(cluster, id, body(data)?, revision).await
}

async fn zone_write(cluster: &Cluster, id: String, input: ZoneWrite, revision: u64) -> Reply {
    if !crate::zone::valid_id(&id)
        || !input.limits.valid()
        || (!input.id.is_empty() && input.id != id)
    {
        return Err(Failure::Invalid.into());
    }
    let value = json!({"id":id,"limits":input.limits});
    cluster
        .write(Action::Put {
            collection: Collection::Zone,
            key: id,
            value: value.clone(),
            expected: Some(revision),
        })
        .await?;
    Ok(Json(value))
}

async fn zone_delete(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    authorized(&app, &actor)?
        .write(Action::Delete {
            collection: Collection::Zone,
            key: id,
            expected: None,
        })
        .await?;
    Ok(Json(json!("OK")))
}

type Rules = Vec<crate::media::alias::Rule>;

async fn alias_current(cluster: &Cluster) -> Result<(u64, Rules), ApiError> {
    let state = cluster.committed().await?;
    match state.get(Collection::Alias, "rules") {
        Some(record) => Ok((
            record.revision,
            serde_json::from_value(record.value.clone())?,
        )),
        None => Ok((0, Vec::new())),
    }
}

async fn aliases(State(app): StateArg, Extension(actor): Actor) -> Reply {
    let (_, rules) = alias_current(authorized(&app, &actor)?).await?;
    Ok(Json(json!(rules)))
}

async fn alias_save(cluster: &Cluster, revision: u64, rules: Rules) -> Reply {
    crate::media::alias::Aliases::validate_rules(rules.clone()).map_err(|_| Failure::Invalid)?;
    cluster
        .write(Action::Put {
            collection: Collection::Alias,
            key: "rules".into(),
            value: json!(rules),
            expected: Some(revision),
        })
        .await?;
    Ok(Json(json!("OK")))
}

async fn aliases_replace(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<Rules>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (revision, _) = alias_current(cluster).await?;
    alias_save(cluster, revision, body(data)?).await
}

async fn aliases_add(
    State(app): StateArg,
    Extension(actor): Actor,
    data: Result<Json<crate::media::alias::Rule>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (revision, mut rules) = alias_current(cluster).await?;
    rules.push(body(data)?);
    alias_save(cluster, revision, rules).await
}

#[derive(Deserialize)]
struct AliasQuery {
    pattern: String,
}

async fn alias_get(
    State(app): StateArg,
    Extension(actor): Actor,
    Query(query): Query<AliasQuery>,
) -> Reply {
    let (_, rules) = alias_current(authorized(&app, &actor)?).await?;
    let rule = rules
        .into_iter()
        .find(|rule| rule.pattern == query.pattern)
        .ok_or(Failure::Missing)?;
    Ok(Json(json!(rule)))
}

async fn alias_update(
    State(app): StateArg,
    Extension(actor): Actor,
    Query(query): Query<AliasQuery>,
    data: Result<Json<crate::media::alias::Rule>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (revision, mut rules) = alias_current(cluster).await?;
    let rule = rules
        .iter_mut()
        .find(|rule| rule.pattern == query.pattern)
        .ok_or(Failure::Missing)?;
    *rule = body(data)?;
    alias_save(cluster, revision, rules).await
}

async fn alias_delete(
    State(app): StateArg,
    Extension(actor): Actor,
    Query(query): Query<AliasQuery>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (revision, mut rules) = alias_current(cluster).await?;
    let index = rules
        .iter()
        .position(|rule| rule.pattern == query.pattern)
        .ok_or(Failure::Missing)?;
    rules.remove(index);
    alias_save(cluster, revision, rules).await
}

async fn node_files(
    State(app): StateArg,
    Extension(actor): Actor,
    Path((id, storage)): Path<(u64, String)>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ApiError> {
    authorized(&app, &actor)?
        .remote_file(id, &storage, None, request)
        .await
}

async fn node_file_operation(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
    data: Result<Json<media::Operation>, JsonRejection>,
) -> Result<axum::response::Response, ApiError> {
    let cluster = authorized(&app, &actor)?;
    let id = id.parse().map_err(|_| Failure::Invalid)?;
    let Json(operation) = data.map_err(|rejection| {
        let status = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        };
        ApiError::Http(status, "invalid filesystem operation")
    })?;
    cluster.remote_file_operation(id, operation).await
}

async fn node_file(
    State(app): StateArg,
    Extension(actor): Actor,
    Path((id, storage, path)): Path<(u64, String, String)>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ApiError> {
    authorized(&app, &actor)?
        .remote_file(id, &storage, Some(&path), request)
        .await
}

async fn process_report(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    process_diagnostic(authorized(&app, &actor)?, id, false).await
}

async fn process_probe(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(id): Path<String>,
) -> Reply {
    process_diagnostic(authorized(&app, &actor)?, id, true).await
}

async fn process_diagnostic(cluster: &Cluster, id: String, probe: bool) -> Reply {
    use crate::cluster::diagnostics::Query;
    let (_, job) = find_job(cluster, &id).await?;
    let lease = job.assignment.ok_or(Failure::Unavailable)?;
    let domain = job.config["domain"].as_str().unwrap_or_default().to_owned();
    let query = if probe {
        Query::Probe {
            domain,
            id,
            epoch: lease.epoch,
        }
    } else {
        Query::Report {
            domain,
            id,
            epoch: lease.epoch,
        }
    };
    Ok(Json(cluster.diagnostics(lease.node, query).await?))
}

async fn playout(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(vars): Path<BTreeMap<String, String>>,
    Extension(operation): Extension<media::PlayoutOperation>,
    scope: Scope,
    request: Request,
) -> Result<Response, ApiError> {
    use media::PlayoutOperation::{Keyframe, Status};

    let cluster = enabled(&app)?;
    let id = vars.get("id").ok_or(Failure::Missing)?;
    let action = if matches!(operation, Status | Keyframe) {
        "read"
    } else {
        "write"
    };
    if !actor.allows(&scope.domain, "process", id, action) {
        return Err(ApiError::forbidden("access denied"));
    }
    let (_, job) = find_job(cluster, id).await?;
    let domain = job.config["domain"].as_str().unwrap_or_default();
    if domain != scope.domain {
        return Err(Failure::Missing.into());
    }
    let assignment = job.assignment.ok_or(Failure::Unavailable)?;
    let input = vars.get("input").ok_or(Failure::Missing)?;
    let command = operation
        .command(&vars, request, !actor.administrator())
        .await?;
    cluster
        .worker_playout(
            assignment.node,
            diagnostics::PlayoutRequest {
                key: (scope.domain, id.clone()),
                epoch: assignment.epoch,
                input: input.clone(),
                command,
            },
        )
        .await
}

async fn probe_configuration(
    State(app): StateArg,
    Extension(actor): Actor,
    input: Result<Json<Value>, JsonRejection>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let state = cluster.committed().await?;
    let input = body(input)?;
    for (id, record) in state.records(Collection::Node) {
        let Ok(id) = id.parse::<u64>() else {
            continue;
        };
        let node: Node = serde_json::from_value(record.value.clone())?;
        if node.role.runs_media()
            && !node.disabled
            && !node.draining
            && cluster.report(id).await.is_some()
        {
            return Ok(Json(
                cluster
                    .diagnostics(
                        id,
                        crate::cluster::diagnostics::Query::ProbeConfiguration(input),
                    )
                    .await?,
            ));
        }
    }
    Err(Failure::Unavailable.into())
}

async fn playback(State(app): StateArg, Extension(actor): Actor, Path(id): Path<String>) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let (node, epoch, origin) = cluster.playback_node(&id).await?;
    Ok(Json(
        json!({"node":node,"epoch":epoch,"http_origin":origin}),
    ))
}
