use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::storage::{Error, now_secs};

const COLLECTORS: &[&str] = &["hls", "http", "rtmp", "srt", "flv", "dash"];
const MAX_HISTORY_REFERENCES: usize = 8192;
const MEBIBYTE: u64 = 1024 * 1024;

#[derive(Clone)]
pub struct Limits {
    pub enabled: bool,
    pub total: usize,
    pub per_stream: usize,
    pub idle: Duration,
    pub total_rate: u64,
    pub stream_rate: u64,
    pub session_rate: u64,
}

impl Limits {
    pub fn from_document(doc: &Value) -> Result<Self, Error> {
        let max =
            |field: &str, default: u64| doc[field].as_u64().filter(|v| *v > 0).unwrap_or(default);
        if max("max_sessions", 1024) > 20_000 || max("max_viewers_per_stream", 256) > 20_000 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            enabled: doc["enable"].as_bool().unwrap_or(true),
            total: max("max_sessions", 1024) as usize,
            per_stream: max("max_viewers_per_stream", 256) as usize,
            idle: Duration::from_secs(max("session_timeout_sec", 30).clamp(2, 3600)),
            total_rate: doc["max_bitrate_mbit"]
                .as_u64()
                .unwrap_or(0)
                .saturating_mul(125_000),
            stream_rate: doc["stream_bitrate_kbit"]
                .as_u64()
                .unwrap_or(0)
                .saturating_mul(125),
            session_rate: doc["session_bitrate_kbit"]
                .as_u64()
                .unwrap_or(0)
                .saturating_mul(125),
        })
    }
}

#[derive(Default)]
struct Active {
    data: HashMap<String, Session>,
    finished: HashMap<&'static str, Totals>,
    references: HashMap<(&'static str, String), Totals>,
    deadline: Option<Instant>,
    streams: HashMap<String, Instant>,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    sessions: u64,
    bytes: u64,
}

impl Totals {
    fn record(&mut self, bytes: u64) {
        self.sessions = self.sessions.saturating_add(1);
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn wire(self) -> Value {
        json!({"sessions":self.sessions,"traffic_rx_mb":0,"traffic_tx_mb":self.bytes / MEBIBYTE})
    }
}

struct Session {
    created: u64,
    touched: Instant,
    protocol: &'static str,
    reference: String,
    tx: u64,
    requests: u64,
    deadline: Option<Instant>,
    transfers: u32,
}

pub struct Sessions {
    limits: Limits,
    active: Mutex<Active>,
    key: std::sync::RwLock<Zeroizing<Vec<u8>>>,
    transmitted: std::sync::atomic::AtomicU64,
}

pub struct ViewerIdentity {
    pub subject: String,
    pub generation: Option<String>,
    pub domain: String,
}

#[derive(Deserialize, Serialize)]
struct Token {
    iss: String,
    sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
    #[serde(default)]
    domain: String,
    exp: u64,
    scope: String,
    remote: Vec<ipnet::IpNet>,
}

#[derive(Deserialize, Serialize)]
pub struct TokenRequest {
    #[serde(default, rename = "match")]
    pub scope: String,
    #[serde(default)]
    pub remote: Option<Vec<String>>,
    #[serde(default)]
    pub extra: Value,
    pub ttl_sec: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
}

impl Sessions {
    pub fn new(limits: Limits, key: Zeroizing<Vec<u8>>) -> Self {
        Self {
            limits,
            active: Default::default(),
            key: std::sync::RwLock::new(key),
            transmitted: Default::default(),
        }
    }

    pub(crate) fn metrics(&self) -> (usize, u64) {
        (
            self.state().data.len(),
            self.transmitted.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn rotate(&self, key: Zeroizing<Vec<u8>>) -> Result<(), Error> {
        *self.key.write().map_err(|_| Error::Unavailable)? = key;
        Ok(())
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn issue(
        &self,
        user: &str,
        generation: Option<&str>,
        domain: &str,
        request: &mut TokenRequest,
    ) -> Result<(), Error> {
        let remote = request.remote.as_deref().unwrap_or_default();
        if request.ttl_sec == 0
            || request.ttl_sec > 604_800
            || request.scope.len() > 1024
            || remote.len() > 16
        {
            return Err(Error::Invalid);
        }
        glob::Pattern::new(&request.scope).map_err(|_| Error::Invalid)?;
        let remote = remote
            .iter()
            .map(|value| {
                value
                    .parse::<ipnet::IpNet>()
                    .or_else(|_| value.parse::<IpAddr>().map(ipnet::IpNet::from))
                    .map_err(|_| Error::Invalid)
            })
            .collect::<Result<_, _>>()?;
        let claim = Token {
            iss: "datarhei-core-media".into(),
            sub: user.into(),
            generation: generation.map(str::to_owned),
            domain: domain.to_owned(),
            exp: now_secs(SystemTime::now()) + request.ttl_sec,
            scope: request.scope.clone(),
            remote,
        };
        let key = self.key.read().map_err(|_| Error::Unavailable)?;
        let key = EncodingKey::from_secret(&key).map_err(|_| Error::Unavailable)?;
        request.token = jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claim, &key)
            .map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    pub fn validate_token(
        &self,
        token: &str,
        paths: &[&str],
        peer: Option<IpAddr>,
    ) -> Option<ViewerIdentity> {
        if token.len() > 4096 {
            return None;
        }
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        validation.set_issuer(&["datarhei-core-media"]);
        let Ok(key) = self.key.read() else {
            return None;
        };
        let Ok(key) = DecodingKey::from_secret(&key) else {
            return None;
        };
        let Ok(token) = jsonwebtoken::decode::<Token>(token, &key, &validation) else {
            return None;
        };
        let claim = token.claims;
        let allowed = now_secs(SystemTime::now()) < claim.exp
            && (claim.scope.is_empty()
                || glob::Pattern::new(&claim.scope)
                    .is_ok_and(|pattern| paths.iter().all(|path| pattern.matches(path))))
            && (claim.remote.is_empty()
                || peer.is_some_and(|peer| claim.remote.iter().any(|net| net.contains(&peer))));
        allowed.then_some(ViewerIdentity {
            subject: claim.sub,
            generation: claim.generation,
            domain: claim.domain,
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Active> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idle = self.limits.idle;
        let Active {
            data,
            finished,
            references,
            ..
        } = &mut *active;
        data.retain(|_, item| {
            if item.transfers > 0 || item.touched.elapsed() < idle {
                return true;
            }
            if self.limits.enabled {
                finished.entry(item.protocol).or_default().record(item.tx);
                let key = (item.protocol, item.reference.clone());
                if references.len() < MAX_HISTORY_REFERENCES || references.contains_key(&key) {
                    references.entry(key).or_default().record(item.tx);
                }
            }
            false
        });
        active
    }

    pub fn open(
        self: &Arc<Self>,
        requested: Option<&str>,
        protocol: &'static str,
        reference: &str,
    ) -> Result<Transfer, Error> {
        let mut active = self.state();
        let id = if let Some(id) = requested.filter(|id| {
            active.data.get(*id).is_some_and(|s| {
                s.protocol == protocol && (protocol == "hls" || s.reference == reference)
            })
        }) {
            id.to_owned()
        } else {
            if active.data.len() >= self.limits.total
                || active
                    .data
                    .values()
                    .filter(|item| item.reference == reference && item.protocol == protocol)
                    .count()
                    >= self.limits.per_stream
            {
                return Err(Error::Full);
            }
            let id = uuid::Uuid::new_v4().simple().to_string();
            active.data.insert(
                id.clone(),
                Session {
                    created: now_secs(SystemTime::now()),
                    touched: Instant::now(),
                    protocol,
                    reference: reference.to_owned(),
                    tx: 0,
                    requests: 0,
                    deadline: None,
                    transfers: 0,
                },
            );
            id
        };
        let session = active.data.get_mut(&id).ok_or(Error::Unavailable)?;
        if session.transfers >= 16 {
            return Err(Error::Full);
        }
        session.touched = Instant::now();
        session.requests += 1;
        session.transfers += 1;
        Ok(Transfer {
            owner: self.clone(),
            id,
        })
    }

    pub fn view(&self, collectors: &str, summary: bool) -> Value {
        let state = self.state();
        let selection: Vec<_> = if collectors == "all" {
            COLLECTORS.to_vec()
        } else {
            collectors.split(',').take(32).collect()
        };
        let mut result = json!({});
        for protocol in selection {
            if result.get(protocol).is_some() {
                continue;
            }
            let enabled = self.limits.enabled && COLLECTORS.contains(&protocol);
            let mut total_rate = 0.0;
            let list:Vec<_>=state.data.iter().filter(|(_,s)|s.protocol==protocol && enabled)
                .map(|(id,s)| {
                    let elapsed=now_secs(SystemTime::now()).saturating_sub(s.created).max(1);
                    let rate=s.tx as f64 / (128.0 * elapsed as f64);
                    total_rate+=rate;
                    let mut item=json!({"id":id,"reference":s.reference,"created_at":s.created,"local":"","remote":"","extra":{},
                        "bytes_rx":0,"bytes_tx":s.tx,"bandwidth_rx_kbit":0,"bandwidth_tx_kbit":rate});
                    if protocol=="hls" {item["hls"]=json!({"hls_variants":[],"hls_segments":{"requests":s.requests},
                        "http_status":{},"bandwidth_tx_bits":{"min":0,"max":0,"avg":rate*1024.0}});}
                    item
                }).collect();
            if summary {
                let count = list.len();
                let references: serde_json::Map<_, _> = state
                    .references
                    .iter()
                    .filter(|((collector, _), _)| *collector == protocol)
                    .map(|((_, name), counts)| (name.clone(), counts.wire()))
                    .collect();
                let mut history = state
                    .finished
                    .get(protocol)
                    .copied()
                    .unwrap_or_default()
                    .wire();
                history["reference"] = json!(references);
                history["local"] = json!({});
                history["remote"] = json!({});
                result[protocol] = json!({"active":{"list":list,"sessions":count,"bandwidth_rx_mbit":0,
                    "bandwidth_tx_mbit":total_rate/1024.0,"max_sessions":if enabled {self.limits.total} else {0},
                    "max_bandwidth_rx_mbit":0,"max_bandwidth_tx_mbit":if enabled {self.limits.total_rate as f64 / 131072.0} else {0.0}},
                    "summary":history});
            } else {
                result[protocol] = json!(list);
            }
        }
        result
    }

    pub fn counts(&self, reference: &str) -> (usize, u64) {
        let state = self.state();
        if !self.limits.enabled {
            return (0, 0);
        }
        (
            state
                .data
                .values()
                .filter(|s| s.protocol == "hls" && s.reference.starts_with(reference))
                .count(),
            state
                .references
                .iter()
                .filter(|((protocol, key), _)| *protocol == "hls" && key.starts_with(reference))
                .fold(0u64, |total, (_, stats)| {
                    total.saturating_add(stats.sessions)
                }),
        )
    }
}

pub struct Transfer {
    owner: Arc<Sessions>,
    pub id: String,
}

impl Transfer {
    pub async fn account(&self, bytes: usize) -> Result<(), Error> {
        let at = {
            let mut state = self.owner.state();
            let session = state.data.get_mut(&self.id).ok_or(Error::Unavailable)?;
            session.touched = Instant::now();
            session.tx = session.tx.saturating_add(bytes as u64);
            let now = Instant::now();
            let mut at = pace(
                &mut session.deadline,
                self.owner.limits.session_rate,
                bytes,
                now,
            )?;
            let reference = session.reference.clone();
            at = at.max(pace(
                &mut state.deadline,
                self.owner.limits.total_rate,
                bytes,
                now,
            )?);
            if self.owner.limits.stream_rate > 0 {
                if state.streams.len() >= 4096 {
                    state.streams.retain(|_, deadline| *deadline > now);
                }
                if state.streams.len() >= 4096 && !state.streams.contains_key(&reference) {
                    return Err(Error::Full);
                }
                let mut previous = state.streams.get(&reference).copied();
                at = at.max(pace(
                    &mut previous,
                    self.owner.limits.stream_rate,
                    bytes,
                    now,
                )?);
                if let Some(deadline) = previous {
                    state.streams.insert(reference, deadline);
                }
            }
            at
        };
        tokio::time::sleep_until(at.into()).await;
        self.owner
            .transmitted
            .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if let Some(session) = self.owner.state().data.get_mut(&self.id) {
            session.transfers = session.transfers.saturating_sub(1);
            session.touched = Instant::now();
        }
    }
}

fn pace(
    deadline: &mut Option<Instant>,
    rate: u64,
    bytes: usize,
    now: Instant,
) -> Result<Instant, Error> {
    if rate == 0 {
        return Ok(now);
    }
    let at = deadline.unwrap_or(now).max(now);
    let next = at + Duration::from_secs_f64(bytes as f64 / rate as f64);
    if next.duration_since(now) > Duration::from_secs(5) {
        return Err(Error::Full);
    }
    *deadline = Some(next);
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_history_counts_expired_sessions_by_collector() {
        let limits = Limits::from_document(&json!({"session_timeout_sec":2})).unwrap();
        let sessions = Arc::new(Sessions::new(limits, Zeroizing::new(vec![1; 32])));
        let hls = sessions.open(None, "hls", "/live").unwrap();
        let http = sessions.open(None, "http", "/live").unwrap();
        hls.account(2 * MEBIBYTE as usize).await.unwrap();
        http.account(MEBIBYTE as usize).await.unwrap();
        assert_eq!(sessions.counts("/live"), (1, 0));
        assert_eq!(sessions.view("hls", true)["hls"]["summary"]["sessions"], 0);
        drop((hls, http));
        for session in sessions.state().data.values_mut() {
            session.touched -= Duration::from_secs(3);
        }
        let view = sessions.view("hls,http,unknown", true);
        assert_eq!(view["hls"]["active"]["sessions"], 0);
        assert_eq!(view["hls"]["summary"]["sessions"], 1);
        assert_eq!(
            view["hls"]["summary"]["reference"]["/live"]["traffic_tx_mb"],
            2
        );
        assert_eq!(view["http"]["summary"]["traffic_tx_mb"], 1);
        assert_eq!(view["unknown"]["active"]["max_sessions"], 0);
        assert_eq!(sessions.counts("/live"), (0, 1));
        assert_eq!(sessions.view("", false), json!({"": []}));
    }
}
