// OpenRaft defines the error types returned by its storage and transport traits.
#![allow(clippy::result_large_err)]

use std::{collections::BTreeMap, io::Cursor, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Extension, State},
    http::{Method, StatusCode},
    routing::post,
};
use hyper_util::rt::TokioIo;
use openraft::{
    RaftNetworkFactory,
    alias::VoteOf,
    errors::{RPCError, RaftError, Unreachable},
    impls::BasicNode,
    network::RPCOption,
    raft::{
        AppendEntriesRequest, AppendEntriesResponse, ReadPolicy, TransferLeaderRequest,
        TransferLeaderResponse, VoteRequest, VoteResponse,
    },
};
use openraft_legacy::network_v1::{
    Adapter, ChunkedSnapshotReceiver, InstallSnapshotError, InstallSnapshotRequest,
    InstallSnapshotResponse, RaftNetwork,
};
use rustls::{
    ServerConfig,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};
use serde::{
    Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::{Peer, Raft, Types, model::MAX_STATE};
use crate::StartupError;

const MAX_MESSAGE: usize = 1_048_576;
pub(super) const VERSION: &str = "/internal/cluster/v1";
const PLACEMENT_GROUPS_PATH: &str = "/placement/groups";
const RELOCATION_CANCEL_PATH: &str = "/placement/cancel-relocation";
const GPU_SESSIONS_PATH: &str = "/placement/gpu-sessions";
const PROCESS_REFERENCES_PATH: &str = "/placement/process-references";
const ZONE_ROUTING_PATH: &str = "/placement/zone-routing";
const PUBLIC_TLS_PATH: &str = "/features/public-tls";

#[derive(Clone, Copy)]
pub(crate) enum PlacementFeature {
    Groups,
    CancelRelocation,
    GpuSessions,
    ProcessReferences,
    ZoneRouting,
    PublicTls,
}

#[derive(Clone)]
pub struct Network {
    transport: watch::Sender<Arc<Transport>>,
    pub peers: Arc<BTreeMap<u64, Peer>>,
    pub cluster: Arc<str>,
}

pub(super) struct Transport {
    server: Arc<ServerConfig>,
    client: reqwest::Client,
    pins: BTreeMap<Vec<u8>, u64>,
}

impl Network {
    pub(super) fn new(
        transport: Transport,
        peers: Arc<BTreeMap<u64, Peer>>,
        cluster: Arc<str>,
    ) -> Self {
        Self {
            transport: watch::Sender::new(Arc::new(transport)),
            peers,
            cluster,
        }
    }

    pub(super) fn replace_transport(&self, transport: Transport) {
        self.transport.send_replace(Arc::new(transport));
    }

    pub(super) fn client(&self) -> reqwest::Client {
        self.transport.borrow().client.clone()
    }

    pub(super) async fn supports_placement(&self, id: u64, feature: PlacementFeature) -> bool {
        let Some(peer) = self.peers.get(&id) else {
            return false;
        };
        let path = match feature {
            PlacementFeature::Groups => PLACEMENT_GROUPS_PATH,
            PlacementFeature::CancelRelocation => RELOCATION_CANCEL_PATH,
            PlacementFeature::GpuSessions => GPU_SESSIONS_PATH,
            PlacementFeature::ProcessReferences => PROCESS_REFERENCES_PATH,
            PlacementFeature::ZoneRouting => ZONE_ROUTING_PATH,
            PlacementFeature::PublicTls => PUBLIC_TLS_PATH,
        };
        self.client()
            .get(format!("{}{VERSION}{path}", peer.address))
            .header("x-castvane-cluster", self.cluster.as_ref())
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|response| response.status() == StatusCode::NO_CONTENT)
    }
}

pub struct Connection {
    network: Network,
    target: u64,
}

pub(super) fn tls(
    ca_pem: &[u8],
    cert: &[u8],
    key: &[u8],
    identity: &[u8],
    pins: BTreeMap<Vec<u8>, u64>,
    name: &ServerName<'_>,
) -> Result<Transport, StartupError> {
    let mut roots = rustls::RootCertStore::empty();
    let mut client_roots = Vec::new();
    for certificate in CertificateDer::pem_slice_iter(ca_pem) {
        let certificate = certificate?;
        roots.add(certificate.clone())?;
        client_roots.push(reqwest::Certificate::from_der(certificate.as_ref())?);
    }
    if roots.is_empty() {
        return Err("cluster CA contains no valid certificates".into());
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let roots = Arc::new(roots);
    let auth = rustls::server::WebPkiClientVerifier::builder_with_provider(
        roots.clone(),
        provider.clone(),
    )
    .build()?;
    let chain = CertificateDer::pem_slice_iter(cert).collect::<Result<Vec<_>, _>>()?;
    let (leaf, intermediates) = chain
        .split_first()
        .ok_or("missing cluster node certificate")?;
    let now = UnixTime::now();
    auth.verify_client_cert(leaf, intermediates, now)?;
    let verify = WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build()?;
    verify.verify_server_cert(leaf, intermediates, name, &[], now)?;
    let server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(auth)
        .with_single_cert(chain, PrivateKeyDer::from_pem_slice(key)?)?;
    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .tls_certs_only(client_roots)
        .identity(reqwest::Identity::from_pem(identity)?)
        .min_tls_version(reqwest::tls::Version::TLS_1_3)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_secs(3))
        .build()?;
    Ok(Transport {
        server: Arc::new(server),
        client,
        pins,
    })
}

impl RaftNetworkFactory<Types> for Network {
    type Network = Adapter<Types, Connection, Cursor<Vec<u8>>>;
    async fn new_client(&mut self, target: u64, _node: &BasicNode) -> Self::Network {
        Connection {
            network: self.clone(),
            target,
        }
        .into_v2()
    }
}

impl Connection {
    async fn call<T: DeserializeOwned, E: std::error::Error>(
        &self,
        path: &str,
        body: impl Serialize,
        option: RPCOption,
    ) -> Result<T, RPCError<Types, E>> {
        let unavailable = |error: &str| {
            RPCError::Unreachable(Unreachable::new(&std::io::Error::other(error.to_owned())))
        };
        let peer = self
            .network
            .peers
            .get(&self.target)
            .ok_or_else(|| unavailable("peer is not provisioned"))?;
        let response = self
            .network
            .client()
            .post(format!("{}{VERSION}/{path}", peer.address))
            .header("x-castvane-cluster", self.network.cluster.as_ref())
            .json(&body)
            .timeout(option.hard_ttl())
            .send()
            .await
            .map_err(|error| RPCError::Unreachable(Unreachable::new(&error)))?;
        if !response.status().is_success() {
            return Err(unavailable("cluster peer rejected the RPC"));
        }
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| RPCError::Unreachable(Unreachable::new(&error)))?
        {
            if bytes.len() + chunk.len() > MAX_MESSAGE {
                return Err(unavailable("cluster RPC response exceeds limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let result: Result<T, IgnoredAny> = serde_json::from_slice(&bytes)
            .map_err(|error| RPCError::Unreachable(Unreachable::new(&error)))?;
        result.map_err(|_| unavailable("cluster peer could not complete the RPC"))
    }
}

impl RaftNetwork<Types> for Connection {
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<Types>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<Types>, RPCError<Types, RaftError<Types>>> {
        self.call("append", rpc, option).await
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types, RaftError<Types>>> {
        self.call("vote", rpc, option).await
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<Types>,
        option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<Types>,
        RPCError<Types, RaftError<Types, InstallSnapshotError>>,
    > {
        self.call("snapshot", rpc, option).await
    }

    async fn transfer_leader(
        &mut self,
        rpc: TransferLeaderRequest<Types>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<Types>, RPCError<Types>> {
        self.call("transfer-leader", rpc, option).await
    }
}

fn sender(peer: u64, vote: VoteOf<Types>) -> Result<(), StatusCode> {
    if vote.leader_id().node_id == peer {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

pub async fn serve(
    listener: TcpListener,
    network: Network,
    raft: Raft,
    stop: CancellationToken,
    telemetry: super::work::SharedTelemetry,
    worker: super::diagnostics::Worker,
) {
    let Network {
        transport, cluster, ..
    } = network;
    let files = Router::new().nest(
        VERSION,
        super::files::routes(raft.clone(), worker.media.clone()),
    );
    let events = Router::new().nest(
        VERSION,
        crate::api::operations::peer_event_routes(raft.clone(), worker.clone()),
    );
    let diagnostics = Router::new().nest(VERSION, super::diagnostics::routes(raft.clone(), worker));
    let routes = Router::new()
        .nest(
            VERSION,
            Router::new()
                .route(
                    PLACEMENT_GROUPS_PATH,
                    axum::routing::get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    RELOCATION_CANCEL_PATH,
                    axum::routing::get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    GPU_SESSIONS_PATH,
                    axum::routing::get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    PROCESS_REFERENCES_PATH,
                    axum::routing::get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    ZONE_ROUTING_PATH,
                    axum::routing::get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    PUBLIC_TLS_PATH,
                    axum::routing::get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    "/read-fence",
                    post(|State(raft): State<Raft>| async move {
                        raft.ensure_linearizable(ReadPolicy::ReadIndex)
                            .await
                            .map(|fence| Json(*fence.log_id()))
                            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                    }),
                )
                .route(
                    "/telemetry",
                    post(move || {
                        let state = telemetry.clone();
                        async move { Json(state.read().await.clone()) }
                    }),
                )
                .route(
                    "/append",
                    post(
                        |State(raft): State<Raft>,
                         Extension(peer): Extension<u64>,
                         Json(rpc): Json<AppendEntriesRequest<Types>>| async move {
                            sender(peer, rpc.vote)?;
                            Ok::<_, StatusCode>(Json(
                                raft.append_entries(rpc)
                                    .await
                                    .map(AppendEntriesResponse::from),
                            ))
                        },
                    ),
                )
                .route(
                    "/vote",
                    post(
                        |State(raft): State<Raft>,
                         Extension(peer): Extension<u64>,
                         Json(rpc): Json<VoteRequest<Types>>| async move {
                            sender(peer, rpc.vote)?;
                            Ok::<_, StatusCode>(Json(raft.vote(rpc).await))
                        },
                    ),
                )
                .route(
                    "/transfer-leader",
                    post(
                        |State(raft): State<Raft>,
                         Extension(peer): Extension<u64>,
                         Json(rpc): Json<TransferLeaderRequest<Types>>| async move {
                            sender(peer, *rpc.from_leader())?;
                            if rpc.to_node_id() != raft.node_id() {
                                return Err(StatusCode::BAD_REQUEST);
                            }
                            Ok(Json(raft.handle_transfer_leader(rpc).await))
                        },
                    ),
                )
                .route(
                    "/snapshot",
                    post(
                        |State(raft): State<Raft>,
                         Extension(peer): Extension<u64>,
                         Json(rpc): Json<InstallSnapshotRequest<Types>>| async move {
                            sender(peer, rpc.vote)?;
                            if rpc.offset.saturating_add(rpc.data.len() as u64)
                                > (MAX_STATE + 64 * 1024) as u64
                            {
                                return Err(StatusCode::PAYLOAD_TOO_LARGE);
                            }
                            Ok(Json(raft.install_snapshot(rpc).await))
                        },
                    ),
                ),
        )
        .layer(DefaultBodyLimit::max(MAX_MESSAGE))
        .with_state(raft)
        .merge(files)
        .merge(diagnostics)
        .merge(events);
    let slots = Arc::new(Semaphore::new(64));
    loop {
        let accepted = tokio::select! {
            _ = stop.cancelled() => break,
            value = listener.accept() => value,
        };
        let Ok((tcp, _)) = accepted else {
            break;
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let mut generation = transport.subscribe();
        let current = Arc::clone(&generation.borrow_and_update());
        let acceptor = TlsAcceptor::from(current.server.clone());
        let routes = routes.clone();
        let stop = stop.clone();
        let cluster = cluster.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let socket = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                _ = generation.changed() => return,
                result = tokio::time::timeout(Duration::from_secs(3), acceptor.accept(tcp)) => {
                    let Ok(Ok(socket)) = result else { return };
                    socket
                }
            };
            let Some(cert) = socket
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|chain| chain.first())
            else {
                return;
            };
            let Some(&id) = current.pins.get(cert.as_ref()) else {
                return;
            };
            let routes = routes.layer(Extension(id));
            let service = hyper::service::service_fn(
                move |request: hyper::Request<hyper::body::Incoming>| {
                    let routes = routes.clone();
                    let cluster = cluster.clone();
                    async move {
                        if request
                            .headers()
                            .get("x-castvane-cluster")
                            .and_then(|value| value.to_str().ok())
                            != Some(cluster.as_ref())
                        {
                            return Ok(axum::response::IntoResponse::into_response(
                                StatusCode::FORBIDDEN,
                            ));
                        }
                        let timeout =
                            match (request.method(), request.uri().path().strip_prefix(VERSION)) {
                                (&Method::PUT, Some(super::files::OPERATION_PATH)) => {
                                    super::files::OPERATION_TIMEOUT
                                }
                                (&Method::POST, Some(super::diagnostics::PLAYOUT_PATH)) => {
                                    super::diagnostics::PLAYOUT_TIMEOUT
                                }
                                _ => Duration::from_secs(4),
                            };
                        match tokio::time::timeout(timeout, routes.oneshot(request)).await {
                            Ok(result) => result,
                            Err(_) => Ok(axum::response::IntoResponse::into_response(
                                StatusCode::REQUEST_TIMEOUT,
                            )),
                        }
                    }
                },
            );
            tokio::select! {
                biased;
                _ = stop.cancelled() => {},
                _ = generation.changed() => {},
                _ = hyper::server::conn::http1::Builder::new().timer(hyper_util::rt::TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(5)).serve_connection(TokioIo::new(crate::http_server::WriteDeadline::new(socket)),service) => {},
            }
        });
    }
}
