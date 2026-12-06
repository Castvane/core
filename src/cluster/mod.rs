pub(crate) mod diagnostics;
pub(crate) mod files;
pub mod model;
mod network;
mod playback;
pub(crate) mod public_tls;
mod references;
mod storage;
pub(crate) mod work;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::TryStreamExt;
use openraft::{
    Precondition, ServerState,
    alias::LogIdOf,
    impls::{BasicNode, ChangeMembers},
    raft::{ReadPolicy, WriteOption},
    rt::{Instant as _, WatchReceiver},
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    net::TcpListener,
    sync::{Mutex, Semaphore},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{StartupError, persistence::Store};
use model::{Action, Applied, CodecSessions, Collection, Command, Data, Node, Role, valid_key};
use network::Network;
pub(crate) use network::PlacementFeature;
use storage::SqliteStore;

openraft::declare_raft_types!(pub Types: D = Command, R = Applied);
pub type Raft = openraft::Raft<Types, SqliteStore>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub cluster: String,
    pub id: u64,
    pub bind: std::net::SocketAddr,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub ca: PathBuf,
    pub peers: BTreeMap<u64, PeerConfig>,
    #[serde(default)]
    pub bootstrap: BTreeSet<u64>,
    #[serde(default = "lease_default")]
    pub lease_ms: u64,
    #[serde(default)]
    pub rebalance: Option<Rebalance>,
    #[serde(default)]
    pub gpu_sessions: BTreeMap<String, CodecSessions>,
    public_tls_key: Option<PathBuf>,
    #[serde(default)]
    playback_routes: BTreeMap<String, playback::Route>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rebalance {
    pub above_percent: u8,
    pub below_percent: u8,
    pub cooldown_ms: u64,
    pub memory: Option<PressureThreshold>,
    pub gpu: Option<PressureThreshold>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PressureThreshold {
    pub above_percent: u8,
    pub below_percent: u8,
}

impl Rebalance {
    fn thresholds(&self, uses_gpu: bool) -> [Option<PressureThreshold>; 3] {
        [
            Some(PressureThreshold {
                above_percent: self.above_percent,
                below_percent: self.below_percent,
            }),
            self.memory,
            self.gpu.filter(|_| uses_gpu),
        ]
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    address: String,
    playback_origin: Option<String>,
    rtmp_reader: Option<references::TransportReader>,
    srt_reader: Option<references::TransportReader>,
    certificate: PathBuf,
    next_certificate: Option<PathBuf>,
    enrollment_expires_at: Option<String>,
    #[serde(default)]
    node: Node,
}

pub struct Peer {
    pub address: String,
    pub playback_origin: Option<String>,
    rtmp_reader: Option<references::TransportReader>,
    srt_reader: Option<references::TransportReader>,
    enrollment_expires_at: Option<OffsetDateTime>,
    pub node: Node,
}

pub struct Cluster {
    pub id: u64,
    pub name: String,
    pub raft: Raft,
    pub peers: Arc<BTreeMap<u64, Peer>>,
    store: SqliteStore,
    stop: CancellationToken,
    network: Network,
    telemetry: work::SharedTelemetry,
    file_listings: Semaphore,
    playback_routes: BTreeMap<String, playback::Route>,
    playback_slots: Semaphore,
    topology: Mutex<()>,
    tls_reload: Mutex<()>,
    settings_file: PathBuf,
    media_root: PathBuf,
    bind: std::net::SocketAddr,
    lease_ms: u64,
    rebalance: Option<Rebalance>,
    gpu_sessions: BTreeMap<String, CodecSessions>,
    pub(crate) public_tls_key: Option<PathBuf>,
}

async fn bounded_file(path: &Path) -> Result<Vec<u8>, StartupError> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(262_145).read_to_end(&mut bytes).await?;
    if bytes.len() > 262_144 {
        return Err("cluster configuration file exceeds 256 KiB".into());
    }
    Ok(bytes)
}

impl Settings {
    pub async fn read(path: &Path) -> Result<Self, StartupError> {
        let settings: Self = serde_json::from_slice(&bounded_file(path).await?)?;
        if !model::valid_gpu_sessions(&settings.gpu_sessions) {
            return Err("invalid cluster gpu_sessions limits".into());
        }
        if settings.playback_routes.len() > 256
            || settings
                .playback_routes
                .iter()
                .any(|(path, route)| !route.valid(path))
            || settings.peers.values().any(|peer| {
                peer.rtmp_reader
                    .as_ref()
                    .is_some_and(|reader| !reader.valid("rtmp"))
                    || peer
                        .srt_reader
                        .as_ref()
                        .is_some_and(|reader| !reader.valid("srt"))
            })
        {
            return Err("invalid cluster playback routes or transport reader configuration".into());
        }
        if !valid_key(&settings.cluster)
            || !(8000..=30000).contains(&settings.lease_ms)
            || settings.rebalance.as_ref().is_some_and(|rule| {
                rule.thresholds(true)
                    .into_iter()
                    .flatten()
                    .any(|threshold| {
                        threshold.above_percent > 100
                            || threshold.below_percent >= threshold.above_percent
                    })
                    || !(30_000..=3_600_000).contains(&rule.cooldown_ms)
            })
            || settings.id == 0
            || settings.peers.contains_key(&0)
            || !settings.peers.contains_key(&settings.id)
            || settings.peers.len() > 32
            || !settings.bootstrap.is_empty()
                && (!settings.bootstrap.contains(&settings.id)
                    || settings.bootstrap.iter().any(|id| {
                        settings
                            .peers
                            .get(id)
                            .is_none_or(|peer| peer.node.role == Role::Worker)
                    }))
        {
            return Err("invalid cluster identity, peer list, or bootstrap membership".into());
        }
        Ok(settings)
    }
    async fn transport(&self, media_root: &Path) -> Result<network::Transport, StartupError> {
        let key_path = tokio::fs::canonicalize(&self.private_key).await?;
        #[cfg(unix)]
        let metadata = tokio::fs::metadata(&key_path).await?;
        #[cfg(windows)]
        let metadata = tokio::fs::symlink_metadata(&self.private_key).await?;
        if !metadata.is_file()
            || !crate::platform::private_metadata(&metadata)
            || key_path.starts_with(media_root)
        {
            return Err(
                "cluster private key must be a private regular file outside public media".into(),
            );
        }
        let cert = bounded_file(&self.certificate).await?;
        let key = Zeroizing::new(bounded_file(&key_path).await?);
        let ca = bounded_file(&self.ca).await?;
        let local = CertificateDer::from_pem_slice(&cert)?;
        let mut identity = Zeroizing::new(cert.clone());
        identity.push(b'\n');
        identity.extend_from_slice(&key);
        let mut pins = BTreeMap::new();
        let mut local_pinned = false;
        for (id, peer) in &self.peers {
            for path in std::iter::once(&peer.certificate).chain(peer.next_certificate.as_ref()) {
                let pinned = CertificateDer::from_pem_slice(&bounded_file(path).await?)?;
                if pins.insert(pinned.as_ref().to_vec(), *id).is_some() {
                    return Err("cluster peer certificate pins must be unique".into());
                }
                local_pinned |= *id == self.id && pinned == local;
            }
        }
        if !local_pinned {
            return Err("cluster local certificate must match a local peer pin".into());
        }
        let address = url::Url::parse(&self.peers[&self.id].address)?;
        let hostname = address
            .host_str()
            .ok_or("cluster local origin needs a host")?;
        let server_name =
            rustls::pki_types::ServerName::try_from(hostname.trim_matches(['[', ']']))?;
        network::tls(&ca, &cert, &key, &identity, pins, &server_name)
    }
}

impl Cluster {
    pub(crate) async fn public_tls_key_path(&self) -> Result<&Path, StartupError> {
        let path = self
            .public_tls_key
            .as_deref()
            .ok_or("cluster ACME requires public_tls_key in the cluster configuration")?;
        if tokio::fs::canonicalize(path)
            .await?
            .starts_with(&self.media_root)
        {
            return Err("public TLS encryption key must be outside public media".into());
        }
        Ok(path)
    }
    pub async fn start(
        settings: Settings,
        settings_file: PathBuf,
        store: &Store,
        media_root: &Path,
        worker: diagnostics::Worker,
    ) -> Result<Arc<Self>, StartupError> {
        let database = SqliteStore(store.0.clone());
        let transport = settings.transport(media_root).await?;
        let mut peers = BTreeMap::new();
        let mut origins = BTreeSet::new();
        for (id, peer) in settings.peers {
            let address = url::Url::parse(&peer.address)?;
            if address.scheme() != "https"
                || address.port().is_none()
                || address.path() != "/"
                || address.host().is_none()
                || !address.username().is_empty()
                || address.password().is_some()
                || address.query().is_some()
                || address.fragment().is_some()
                || !origins.insert(address.clone())
            {
                return Err(
                    "cluster peer origins must be unique HTTPS addresses with explicit ports"
                        .into(),
                );
            }
            let playback_origin = peer
                .playback_origin
                .as_deref()
                .map(url::Url::parse)
                .transpose()?;
            if playback_origin.as_ref().is_some_and(|origin| {
                origin.scheme() != "https"
                    || origin.host().is_none()
                    || origin.path() != "/"
                    || !origin.username().is_empty()
                    || origin.password().is_some()
                    || origin.query().is_some()
                    || origin.fragment().is_some()
            }) {
                return Err("cluster playback origin must be an HTTPS origin".into());
            }
            let enrollment_expires_at = peer
                .enrollment_expires_at
                .as_deref()
                .map(|value| OffsetDateTime::parse(value, &Rfc3339))
                .transpose()
                .map_err(|_| "cluster peer enrollment deadline must be an RFC3339 timestamp")?;
            peers.insert(
                id,
                Peer {
                    address: address.to_string().trim_end_matches('/').into(),
                    playback_origin: playback_origin
                        .map(|origin| origin.origin().ascii_serialization()),
                    rtmp_reader: peer.rtmp_reader,
                    srt_reader: peer.srt_reader,
                    enrollment_expires_at,
                    node: peer.node,
                },
            );
        }
        let identity = serde_json::to_vec(&(settings.id, &settings.cluster))?;
        let mut tx = store.write().await?;
        sqlx::query("INSERT OR IGNORE INTO cluster_raft_state(key,data) VALUES('identity',?)")
            .bind(&identity)
            .execute(&mut *tx)
            .await?;
        let persisted: Vec<u8> =
            sqlx::query_scalar("SELECT data FROM cluster_raft_state WHERE key='identity'")
                .fetch_one(&mut *tx)
                .await?;
        if persisted != identity {
            return Err("database belongs to another cluster node".into());
        }
        tx.commit().await?;
        let listener = TcpListener::bind(settings.bind).await?;
        let peers = Arc::new(peers);
        let network = Network::new(
            transport,
            peers.clone(),
            Arc::from(settings.cluster.as_str()),
        );
        let config = openraft::Config {
            cluster_name: settings.cluster.clone(),
            election_timeout_min: 800,
            election_timeout_max: 1600,
            heartbeat_interval: 200,
            install_snapshot_timeout: 3000,
            max_payload_entries: 8,
            snapshot_max_chunk_size: 64 * 1024,
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(64),
            replication_lag_threshold: 128,
            max_in_snapshot_log_to_keep: 4,
            ..Default::default()
        }
        .validate()?;
        let raft = Raft::new(
            settings.id,
            Arc::new(config),
            network.clone(),
            database.clone(),
            database.clone(),
        )
        .await?;
        if !settings.bootstrap.is_empty() && !raft.is_initialized().await? {
            let nodes: BTreeMap<u64, BasicNode> = settings
                .bootstrap
                .into_iter()
                .filter_map(|id| {
                    peers
                        .get(&id)
                        .map(|peer| (id, BasicNode::new(peer.address.clone())))
                })
                .collect();
            raft.initialize(nodes).await?;
        }
        let stop = CancellationToken::new();
        let telemetry = Arc::new(tokio::sync::RwLock::new(None));
        tokio::spawn(network::serve(
            listener,
            network.clone(),
            raft.clone(),
            stop.clone(),
            telemetry.clone(),
            worker,
        ));
        Ok(Arc::new(Self {
            id: settings.id,
            name: settings.cluster,
            raft,
            peers,
            store: database,
            stop,
            network,
            telemetry,
            file_listings: Semaphore::new(4),
            playback_routes: settings.playback_routes,
            playback_slots: Semaphore::new(16),
            topology: Mutex::new(()),
            tls_reload: Mutex::new(()),
            settings_file,
            media_root: media_root.to_owned(),
            bind: settings.bind,
            lease_ms: settings.lease_ms,
            rebalance: settings.rebalance,
            gpu_sessions: settings.gpu_sessions,
            public_tls_key: settings.public_tls_key,
        }))
    }

    pub(crate) async fn reload_transport(&self) -> Result<(), StartupError> {
        let _guard = self.tls_reload.lock().await;
        let settings = Settings::read(&self.settings_file).await?;
        if settings.id != self.id
            || settings.cluster != self.name
            || settings.bind != self.bind
            || settings.peers.len() != self.peers.len()
        {
            return Err(
                "cluster transport reload requires the same node, listener and provisioned peers"
                    .into(),
            );
        }
        for (id, peer) in &settings.peers {
            let address = url::Url::parse(&peer.address)?;
            let Some(current) = self.peers.get(id) else {
                return Err("cluster transport reload requires the same peer origins".into());
            };
            if address.as_str().trim_end_matches('/') != current.address {
                return Err("cluster transport reload requires the same peer origins".into());
            }
        }
        let transport = settings.transport(&self.media_root).await?;
        self.network.replace_transport(transport);
        Ok(())
    }

    pub fn readiness(&self) -> (bool, bool) {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let joined = metrics.current_leader.is_some()
            && metrics
                .membership_config
                .membership()
                .get_node(&self.id)
                .is_some();
        let runs_media = self
            .peers
            .get(&self.id)
            .is_some_and(|node| node.node.role != Role::Control);
        (joined, runs_media)
    }

    pub async fn close(&self) {
        self.stop.cancel();
        let _ = self.raft.shutdown().await;
    }

    pub async fn committed(&self) -> Result<Data, Failure> {
        self.quorum().await?;
        self.local().await
    }

    pub async fn local(&self) -> Result<Data, Failure> {
        Ok(self
            .store
            .machine()
            .await
            .map_err(|_| Failure::Unavailable)?
            .data)
    }

    pub async fn event_sources(
        &self,
        kind: &str,
    ) -> Result<Vec<(u64, reqwest::RequestBuilder)>, Failure> {
        self.quorum().await?;
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let sources = metrics
            .membership_config
            .nodes()
            .filter(|(id, _)| **id != self.id)
            .filter_map(|(id, _)| self.peers.get(id).map(|peer| (*id, peer)))
            .map(|(id, peer)| {
                (
                    id,
                    self.network
                        .client()
                        .get(format!(
                            "{}/internal/cluster/v1/events/{kind}",
                            peer.address
                        ))
                        .header("x-castvane-cluster", self.name.as_str())
                        .timeout(Duration::from_secs(310)),
                )
            })
            .collect();
        Ok(sources)
    }

    pub async fn identity(&self, name: &str) -> Result<Option<model::ClusterAccount>, Failure> {
        let state = self.authenticated_state().await?;
        state
            .get(Collection::Identity, name)
            .map(|record| {
                serde_json::from_value(record.value.clone()).map_err(|_| Failure::Unavailable)
            })
            .transpose()
    }

    pub async fn authenticated_state(&self) -> Result<Data, Failure> {
        if self.raft.current_leader().await == Some(self.id) {
            return self.committed().await;
        }
        let leader = self
            .raft
            .current_leader()
            .await
            .ok_or(Failure::Unavailable)?;
        let peer = self.peers.get(&leader).ok_or(Failure::Unavailable)?;
        let mut response = self
            .network
            .client()
            .post(format!("{}/internal/cluster/v1/read-fence", peer.address))
            .header("x-castvane-cluster", self.name.as_str())
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map_err(|_| Failure::Unavailable)?
            .error_for_status()
            .map_err(|_| Failure::Unavailable)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unavailable)? {
            if bytes.len() + chunk.len() > 4096 {
                return Err(Failure::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
        }
        let fence: Option<LogIdOf<Types>> =
            serde_json::from_slice(&bytes).map_err(|_| Failure::Unavailable)?;
        let machine = self
            .store
            .machine()
            .await
            .map_err(|_| Failure::Unavailable)?;
        if machine.last.map(|entry| entry.index) < fence.map(|entry| entry.index) {
            return Err(Failure::Unavailable);
        }
        Ok(machine.data)
    }

    pub async fn quorum(&self) -> Result<(), Failure> {
        tokio::time::timeout(
            Duration::from_secs(3),
            self.raft.ensure_linearizable(ReadPolicy::ReadIndex),
        )
        .await
        .map_err(|_| Failure::Unavailable)?
        .map_err(|_| Failure::Unavailable)?;
        Ok(())
    }

    pub async fn write(&self, action: Action) -> Result<u64, Failure> {
        let reply = tokio::time::timeout(
            Duration::from_secs(4),
            self.raft.client_write(Command { version: 1, action }),
        )
        .await
        .map_err(|_| Failure::Uncertain)?
        .map_err(|_| Failure::Unavailable)?;
        match reply.data {
            Applied::Updated(index) => Ok(index),
            Applied::Missing => Err(Failure::Missing),
            Applied::Conflict => Err(Failure::Conflict),
            Applied::Invalid => Err(Failure::Invalid),
            Applied::InvalidReferences => Err(Failure::InvalidReferences),
            Applied::Full => Err(Failure::Full),
        }
    }

    pub(crate) async fn write_batch(&self, actions: Vec<Action>) -> Result<(), Failure> {
        let count = actions.len();
        if count == 0 {
            return Ok(());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let commands = actions
                .into_iter()
                .map(|action| Command { version: 1, action });
            let mut replies = self
                .raft
                .client_write_many(commands, WriteOption::default())
                .await
                .map_err(|_| Failure::Unavailable)?;
            // Separate log entries can partially apply on conflicts or a leadership change.
            let mut updated = 0;
            while let Some(reply) = replies.try_next().await.map_err(|_| Failure::Uncertain)? {
                if matches!(reply, Ok(reply) if matches!(reply.response, Applied::Updated(_))) {
                    updated += 1;
                }
            }
            if updated != count {
                return Err(Failure::Uncertain);
            }
            Ok(())
        })
        .await
        .map_err(|_| Failure::Uncertain)?
    }

    pub fn about(&self) -> Value {
        let receiver = self.raft.metrics();
        let metrics = receiver.borrow_watched();
        let leader = metrics.current_leader;
        let last_contact = metrics
            .last_quorum_acked
            .map(|ack| ack.into_inner().elapsed().as_millis() as u64);
        let state = if metrics.running_state.is_err() || leader.is_none() {
            "unavailable"
        } else if metrics.state != ServerState::Leader {
            "read-only"
        } else if last_contact.is_some_and(|elapsed| elapsed > 1600) {
            "degraded"
        } else {
            "healthy"
        };
        let voters: BTreeSet<_> = metrics.membership_config.voter_ids().collect();
        let nodes:Vec<_> = metrics.membership_config.nodes().map(|(id,node)| json!({
            "id": id.to_string(),"leader":leader.as_ref() == Some(id),"address":node.addr,
            "voter":voters.contains(id),"name":self.peers.get(id).map(|peer| &peer.node.name)
        })).collect();
        json!({
            "id":self.name, "status":state,"degraded":state=="degraded","domains":[],
            "leader":{"id":leader.map(|id|id.to_string()).unwrap_or_default(),
                "address":leader.and_then(|id|self.peers.get(&id)).map(|peer|&peer.address),"elected_since":0},
            "raft":{"address":self.peers.get(&self.id).map(|peer| &peer.address),
                "state":metrics.state,"num_peers":voters.len(),"last_contact":last_contact,
                "log_term":metrics.current_term,"log_index":metrics.last_log_index,"snapshot_index":metrics.snapshot.map(|log|log.index)},
            "nodes":nodes,"version":env!("CARGO_PKG_VERSION")
        })
    }

    pub fn prometheus(&self) -> String {
        let receiver = self.raft.metrics();
        let metrics = receiver.borrow_watched();
        format!(
            "# TYPE castvane_cluster_is_leader gauge\ncastvane_cluster_is_leader {}\n# TYPE castvane_cluster_voters gauge\ncastvane_cluster_voters {}\n# TYPE castvane_cluster_log_index gauge\ncastvane_cluster_log_index {}\n# TYPE castvane_cluster_applied_index gauge\ncastvane_cluster_applied_index {}\n",
            u8::from(metrics.state == ServerState::Leader),
            metrics.membership_config.voter_ids().count(),
            metrics.last_log_index.unwrap_or(0),
            metrics.last_applied.map_or(0, |log| log.index),
        )
    }

    fn enrollment_allowed(&self, id: u64) -> Result<(), Failure> {
        let peer = self.peers.get(&id).ok_or(Failure::Invalid)?;
        if peer
            .enrollment_expires_at
            .is_some_and(|deadline| deadline <= OffsetDateTime::now_utc())
            && self
                .raft
                .metrics()
                .borrow_watched()
                .membership_config
                .get_node(&id)
                .is_none()
        {
            return Err(Failure::EnrollmentExpired);
        }
        Ok(())
    }

    pub async fn enroll(&self, id: u64) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        let peer = self.peers.get(&id).ok_or(Failure::Invalid)?;
        self.quorum().await?;
        self.enrollment_allowed(id)?;
        self.require_state_features(&[id], &self.local().await?)
            .await?;
        tokio::time::timeout(
            Duration::from_secs(4),
            self.raft
                .add_learner(id, BasicNode::new(peer.address.clone()), false),
        )
        .await
        .map_err(|_| Failure::Uncertain)?
        .map_err(|_| Failure::Unavailable)?;
        if self
            .local()
            .await?
            .get(Collection::Node, &id.to_string())
            .is_some()
        {
            return Ok(());
        }
        let mut node = peer.node.clone();
        node.updated_at = crate::engine::unix_now();
        self.write(Action::Put {
            collection: Collection::Node,
            key: id.to_string(),
            value: json!(node),
            expected: Some(0),
        })
        .await?;
        Ok(())
    }

    pub async fn voters(&self, ids: BTreeSet<u64>) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        if ids.is_empty()
            || ids.iter().any(|id| {
                self.peers
                    .get(id)
                    .is_none_or(|peer| peer.node.role == Role::Worker)
            })
        {
            return Err(Failure::Invalid);
        }
        self.quorum().await?;
        for id in &ids {
            self.enrollment_allowed(*id)?;
        }
        let machine = self
            .store
            .machine()
            .await
            .map_err(|_| Failure::Unavailable)?;
        self.require_state_features(&ids.iter().copied().collect::<Vec<_>>(), &machine.data)
            .await?;
        for id in machine
            .membership
            .voter_ids()
            .filter(|id| !ids.contains(id))
        {
            Self::check_drained(&machine.data, id)?;
        }
        tokio::time::timeout(
            Duration::from_secs(8),
            self.raft.change_membership_if(
                ids,
                false,
                [Precondition::LastLogId {
                    last_log_id: machine.last,
                }],
            ),
        )
        .await
        .map_err(|_| Failure::Uncertain)?
        .map_err(|_| Failure::Unavailable)?;
        Ok(())
    }

    async fn require_state_features(&self, members: &[u64], state: &Data) -> Result<(), Failure> {
        if state.uses_placement_groups() {
            self.require_placement_feature(members, PlacementFeature::Groups)
                .await?;
        }
        if state.relocation_cancellation_used {
            self.require_placement_feature(members, PlacementFeature::CancelRelocation)
                .await?;
        }
        if state.gpu_sessions_used {
            self.require_placement_feature(members, PlacementFeature::GpuSessions)
                .await?;
        }
        if state.process_references_used {
            self.require_placement_feature(members, PlacementFeature::ProcessReferences)
                .await?;
        }
        if state.zone_routing {
            self.require_placement_feature(members, PlacementFeature::ZoneRouting)
                .await?;
        }
        if state.public_tls_used {
            self.require_placement_feature(members, PlacementFeature::PublicTls)
                .await?;
        }
        Ok(())
    }

    async fn require_placement_feature(
        &self,
        members: &[u64],
        feature: PlacementFeature,
    ) -> Result<(), Failure> {
        use futures_util::{StreamExt, stream};
        let mut results =
            stream::iter(members.iter().copied())
                .map(|id| async move {
                    id == self.id || self.network.supports_placement(id, feature).await
                })
                .buffer_unordered(8);
        while let Some(ready) = results.next().await {
            if !ready {
                return Err(match feature {
                    PlacementFeature::Groups => Failure::PlacementUpgrade,
                    PlacementFeature::CancelRelocation => Failure::RelocationUpgrade,
                    PlacementFeature::GpuSessions => Failure::GpuSessionsUpgrade,
                    PlacementFeature::ProcessReferences => Failure::ProcessReferencesUpgrade,
                    PlacementFeature::ZoneRouting => Failure::ZoneRoutingUpgrade,
                    PlacementFeature::PublicTls => Failure::PublicTlsUpgrade,
                });
            }
        }
        Ok(())
    }

    async fn require_current_placement_feature(
        &self,
        feature: PlacementFeature,
    ) -> Result<(), Failure> {
        self.quorum().await?;
        let members: Vec<_> = self
            .raft
            .metrics()
            .borrow_watched()
            .membership_config
            .nodes()
            .map(|(id, _)| *id)
            .collect();
        self.require_placement_feature(&members, feature).await
    }

    pub(crate) async fn write_placement(
        &self,
        action: Action,
        features: &[PlacementFeature],
    ) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        for &feature in features {
            self.require_current_placement_feature(feature).await?;
        }
        self.write(action).await?;
        Ok(())
    }

    pub(crate) async fn cancel_relocation(
        &self,
        key: String,
        revision: u64,
        epoch: u64,
    ) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        self.require_current_placement_feature(PlacementFeature::CancelRelocation)
            .await?;
        self.write(Action::CancelRelocation {
            key,
            revision,
            epoch,
            now_ms: work::now_ms(),
        })
        .await?;
        Ok(())
    }

    pub async fn transfer_leadership(&self, target: u64) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        self.quorum().await?;
        if !self.peers.contains_key(&target) {
            return Err(Failure::Missing);
        }
        let voter = self
            .raft
            .metrics()
            .borrow_watched()
            .membership_config
            .voter_ids()
            .any(|id| id == target);
        if !voter {
            return Err(Failure::Invalid);
        }
        if target == self.id {
            return Ok(());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            self.raft
                .trigger()
                .transfer_leader(target)
                .await
                .map_err(|_| Failure::Unavailable)?;
            self.raft
                .wait(None)
                .current_leader(target, "leadership transfer")
                .await
                .map_err(|_| Failure::Unavailable)?;
            Ok(())
        })
        .await
        .map_err(|_| Failure::Uncertain)?
    }

    pub async fn node_state(&self, id: u64) -> Result<Value, Failure> {
        self.quorum().await?;
        let machine = self
            .store
            .machine()
            .await
            .map_err(|_| Failure::Unavailable)?;
        if machine.membership.get_node(&id).is_none() {
            return Err(Failure::Missing);
        }
        machine
            .data
            .get(Collection::Node, &id.to_string())
            .map(|record| record.value.clone())
            .ok_or(Failure::Missing)
    }

    pub async fn set_node_state(
        &self,
        id: u64,
        draining: bool,
        disabled: bool,
    ) -> Result<(), Failure> {
        self.edit_node(id, |node, _| {
            node.draining = draining;
            node.disabled = disabled;
            Ok(())
        })
        .await
    }

    pub(crate) async fn set_failure_domain(
        &self,
        id: u64,
        label: Option<String>,
    ) -> Result<(), Failure> {
        if label.as_ref().is_some_and(|label| !valid_key(label)) {
            return Err(Failure::Invalid);
        }
        self.edit_node(id, |node, state| {
            Self::check_drained(state, id)?;
            if let Some(label) = label {
                node.labels.insert(model::FAILURE_DOMAIN.to_owned(), label);
            } else {
                node.labels.remove(model::FAILURE_DOMAIN);
            }
            Ok(())
        })
        .await
    }

    async fn edit_node(
        &self,
        id: u64,
        edit: impl FnOnce(&mut Node, &Data) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        self.quorum().await?;
        let machine = self
            .store
            .machine()
            .await
            .map_err(|_| Failure::Unavailable)?;
        if machine.membership.get_node(&id).is_none() {
            return Err(Failure::Missing);
        }
        let key = id.to_string();
        let record = machine
            .data
            .get(Collection::Node, &key)
            .ok_or(Failure::Missing)?;
        let mut node: Node =
            serde_json::from_value(record.value.clone()).map_err(|_| Failure::Invalid)?;
        edit(&mut node, &machine.data)?;
        node.updated_at = crate::engine::unix_now();
        let value = serde_json::to_value(node).map_err(|_| Failure::Invalid)?;
        self.write(Action::Put {
            collection: Collection::Node,
            key,
            value,
            expected: Some(record.revision),
        })
        .await?;
        Ok(())
    }

    pub async fn remove_member(&self, id: u64) -> Result<(), Failure> {
        let _update = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        self.quorum().await?;
        let machine = self
            .store
            .machine()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let membership = machine.membership;
        if membership.get_node(&id).is_none() {
            return Err(Failure::Missing);
        }
        let voter = membership.voter_ids().any(|voter| voter == id);
        if voter && !membership.voter_ids().any(|voter| voter != id) {
            return Err(Failure::Conflict);
        }
        Self::check_drained(&machine.data, id)?;
        let ids = BTreeSet::from([id]);
        let change = if voter {
            ChangeMembers::RemoveVoters(ids)
        } else {
            ChangeMembers::RemoveNodes(ids)
        };
        tokio::time::timeout(
            Duration::from_secs(8),
            self.raft.change_membership_if(
                change,
                false,
                // Reject a concurrent change to the drain state, assignments or membership.
                [Precondition::LastLogId {
                    last_log_id: machine.last,
                }],
            ),
        )
        .await
        .map_err(|_| Failure::Uncertain)?
        .map_err(|_| Failure::Unavailable)?;
        // OpenRaft hands off leadership after a removal of the local leader commits.
        // Retain the drained node record so a re-enrolled node stays drained.
        Ok(())
    }

    fn check_drained(state: &Data, id: u64) -> Result<(), Failure> {
        let record = state
            .get(Collection::Node, &id.to_string())
            .ok_or(Failure::Conflict)?;
        let node: Node =
            serde_json::from_value(record.value.clone()).map_err(|_| Failure::Invalid)?;
        if !node.draining || state.node_has_assignment(id) {
            return Err(Failure::Conflict);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Invalid,
    Missing,
    Conflict,
    EnrollmentExpired,
    PlacementUpgrade,
    RelocationUpgrade,
    GpuSessionsUpgrade,
    ProcessReferencesUpgrade,
    ZoneRoutingUpgrade,
    PublicTlsUpgrade,
    InvalidReferences,
    Full,
    Unavailable,
    Uncertain,
}

fn lease_default() -> u64 {
    15_000
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::Record;

    #[test]
    fn incoming_relocation_blocks_removing_a_drained_member() {
        let mut state = Data::default();
        state
            .collections
            .entry(Collection::Node)
            .or_default()
            .insert(
                "2".into(),
                Record {
                    revision: 1,
                    value: json!({"draining": true}),
                },
            );
        assert!(Cluster::check_drained(&state, 2).is_ok());
        state
            .collections
            .entry(Collection::Process)
            .or_default()
            .insert(
                "video".into(),
                Record {
                    revision: 2,
                    value: json!({"assignment": {"node": 1, "relocate_to": 2}}),
                },
            );
        assert!(matches!(
            Cluster::check_drained(&state, 2),
            Err(Failure::Conflict)
        ));
    }
}
