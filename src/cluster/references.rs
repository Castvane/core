use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr},
};

use serde_json::Value;
use url::{Host, Url};

use super::{
    Peer,
    model::{Collection, Data, Job},
};
use crate::engine::ProcessReference;

const MAX_DEPTH: usize = 32;

pub(super) fn has_references(config: &Value) -> bool {
    endpoints(config, "input").any(|input| {
        input["address"]
            .as_str()
            .is_some_and(|address| address.starts_with('#'))
    })
}

fn endpoints<'a>(config: &'a Value, field: &str) -> impl Iterator<Item = &'a Value> {
    config[field].as_array().into_iter().flatten()
}

fn has_output(config: &Value, id: &str) -> bool {
    endpoints(config, "output").any(|output| output["id"].as_str() == Some(id))
}

fn matches_output(config: &Value, reference: &ProcessReference<'_>) -> bool {
    config["domain"].as_str().unwrap_or_default() == reference.domain
        && has_output(config, reference.output)
}

fn discover_reader(config: &Value, output: &str, origin: &str) -> Option<String> {
    let address = endpoints(config, "output")
        .find(|candidate| candidate["id"].as_str() == Some(output))?["address"]
        .as_str()?;
    let (mount, suffix) = [
        ("{fs:disk}/", ""),
        ("{diskfs}/", ""),
        ("{fs:mem}/", "memfs"),
        ("{memfs}/", "memfs"),
    ]
    .into_iter()
    .find_map(|(placeholder, mount)| address.strip_prefix(placeholder).map(|path| (mount, path)))?;
    let domain = if mount.is_empty() {
        config["domain"].as_str().unwrap_or_default()
    } else {
        ""
    };
    let mut path = String::new();
    for segment in [mount, domain, suffix] {
        if !segment.is_empty() {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(segment);
        }
    }
    if suffix.is_empty()
        || path.contains(['{', '}', '%', '?', '#', '|'])
        || (mount.is_empty()
            && matches!(
                path.split('/').next()?,
                "api" | "ping" | "metrics" | "healthz" | "readyz" | "memfs"
            ))
        || crate::media::storage::validate_relative_path(&path).is_err()
    {
        return None;
    }
    let mut url = Url::parse(origin).ok()?;
    if url.scheme() != "https" || url.path() != "/" {
        return None;
    }
    url.path_segments_mut()
        .ok()?
        .clear()
        .extend(path.split('/'));
    let address = url.to_string();
    reader_url(&address).then_some(address)
}

fn reader_url(raw: &str) -> bool {
    if raw.len() > 2048
        || raw.contains(['{', '}', '\\'])
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let Some((_, authority)) = raw.split_once("://") else {
        return false;
    };
    if authority.is_empty() || authority.starts_with('/') {
        return false;
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https" | "rtmp" | "rtmps")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return false;
    }
    match url.host() {
        Some(Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            if let Ok(ip) = host.parse::<IpAddr>() {
                return usable_ip(ip);
            }
            let host = host.to_ascii_lowercase();
            !host.is_empty() && host != "localhost" && !host.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => usable_ip(ip.into()),
        Some(Host::Ipv6(ip)) => usable_ip(ip.into()),
        None => false,
    }
}

fn usable_ip(ip: IpAddr) -> bool {
    let usable_v4 = |ip: Ipv4Addr| {
        !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() && !ip.is_multicast()
    };
    match ip {
        IpAddr::V4(ip) => usable_v4(ip),
        IpAddr::V6(ip) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_unicast_link_local()
                && !ip.is_multicast()
                && ip.to_ipv4_mapped().is_none_or(usable_v4)
        }
    }
}
pub(super) fn valid_definition(state: &Data, id: &str, job: &Job) -> bool {
    fn visit<'a>(
        state: &'a Data,
        id: &'a str,
        config: &'a Value,
        active: &mut BTreeSet<&'a str>,
        done: &mut BTreeSet<&'a str>,
    ) -> Option<()> {
        if done.contains(id) {
            return Some(());
        }
        if active.len() >= MAX_DEPTH || !active.insert(id) {
            return None;
        }
        for input in endpoints(config, "input") {
            if let Some(reference) = ProcessReference::parse(input["address"].as_str()?).ok()? {
                let target = &state.get(Collection::Process, reference.id)?.value["config"];
                if !matches_output(target, &reference) {
                    return None;
                }
                visit(state, reference.id, target, active, done)?;
            }
        }
        active.remove(id);
        done.insert(id);
        Some(())
    }
    job.shared_outputs.len() <= 32
        && job
            .shared_outputs
            .iter()
            .all(|(output, url)| has_output(&job.config, output) && reader_url(url))
        && visit(
            state,
            id,
            &job.config,
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
        )
        .is_some()
}

pub(super) struct Projection {
    pub config: Value,
    pub bindings: BTreeMap<String, u64>,
    pub expires_ms: u64,
}

struct DependencyWalk<'a> {
    state: &'a Data,
    jobs: &'a BTreeMap<String, Job>,
    peers: &'a BTreeMap<u64, Peer>,
    now: u64,
    active: BTreeSet<String>,
    projection: Projection,
}

impl DependencyWalk<'_> {
    fn visit(&mut self, id: &str, job: &Job, root: bool) -> Option<()> {
        if self.active.len() >= MAX_DEPTH || !self.active.insert(id.to_owned()) {
            return None;
        }
        let node = job.assignment.as_ref()?.node;
        for (index, input) in endpoints(&job.config, "input").enumerate() {
            let Some(reference) = ProcessReference::parse(input["address"].as_str()?).ok()? else {
                continue;
            };
            if self.active.contains(reference.id) {
                return None;
            }
            let jobs = self.jobs;
            let upstream = jobs.get(reference.id)?;
            let lease = upstream.assignment.as_ref()?;
            if !upstream.desired
                || lease.expires_ms <= self.now
                || !matches_output(&upstream.config, &reference)
                || !self
                    .state
                    .leased_placement_allows(reference.id, upstream, lease.node, self.now)
            {
                return None;
            }
            if lease.node != node {
                let explicit = upstream.shared_outputs.get(reference.output);
                let address = match explicit {
                    Some(address) if reader_url(address) => address.clone(),
                    Some(_) => return None,
                    None => discover_reader(
                        &upstream.config,
                        reference.output,
                        self.peers.get(&lease.node)?.playback_origin.as_deref()?,
                    )?,
                };
                if !reference.source.is_empty()
                    && !address
                        .split_once(':')?
                        .0
                        .eq_ignore_ascii_case(reference.source)
                {
                    return None;
                }
                if root {
                    let input = &mut self.projection.config["input"][index];
                    input["address"] = Value::String(address);
                    if explicit.is_none() {
                        let options = &mut input["options"];
                        if options.is_null() {
                            *options = Value::Array(Vec::new());
                        }
                        options.as_array_mut()?.extend([
                            Value::String("-tls_verify".to_owned()),
                            Value::String("1".to_owned()),
                        ]);
                    }
                }
            }
            self.projection.expires_ms = self.projection.expires_ms.min(lease.expires_ms);
            if self
                .projection
                .bindings
                .insert(reference.id.to_owned(), lease.epoch)
                .is_none()
            {
                self.visit(reference.id, upstream, false)?;
            }
        }
        self.active.remove(id);
        Some(())
    }
}

pub(super) fn project(
    state: &Data,
    jobs: &BTreeMap<String, Job>,
    peers: &BTreeMap<u64, Peer>,
    id: &str,
    job: &Job,
    now: u64,
) -> Option<Projection> {
    let projection = Projection {
        config: job.config.clone(),
        bindings: BTreeMap::new(),
        expires_ms: job.assignment.as_ref()?.expires_ms,
    };
    if !has_references(&job.config) {
        return Some(projection);
    }
    let mut walk = DependencyWalk {
        state,
        jobs,
        peers,
        now,
        active: BTreeSet::new(),
        projection,
    };
    walk.visit(id, job, true)?;
    Some(walk.projection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::model::Record;
    use serde_json::json;

    #[test]
    fn remote_projection_inherits_transitive_ownership_cutoffs() {
        let job = |id, source: &str, node, epoch, expires_ms| {
            serde_json::from_value::<Job>(json!({
                "config":{"id":id,"input":[{"address":source}],"output":[{"id":"out"}]},
                "desired":true,
                "shared_outputs":{"out":"https://media.example.test/live"},
                "assignment":{"node":node,"epoch":epoch,"expires_ms":expires_ms,"resources":{}}
            }))
            .unwrap()
        };
        let mut jobs = BTreeMap::from([
            ("source".to_owned(), job("source", "testsrc2", 1, 10, 8000)),
            (
                "middle".to_owned(),
                job("middle", "#source:output=out", 2, 20, 9000),
            ),
            (
                "sink".to_owned(),
                job("sink", "#middle:output=out:source=https", 3, 30, 10000),
            ),
        ]);
        let mut state = Data::default();
        state.collections.insert(
            Collection::Node,
            (1..=3)
                .map(|id| {
                    (
                        id.to_string(),
                        Record {
                            revision: id,
                            value: json!({}),
                        },
                    )
                })
                .collect(),
        );
        let peers = BTreeMap::new();
        let result = project(&state, &jobs, &peers, "sink", &jobs["sink"], 4000).unwrap();
        assert_eq!(
            result.config["input"][0]["address"],
            "https://media.example.test/live"
        );
        assert_eq!(
            result.bindings,
            BTreeMap::from([("middle".to_owned(), 20), ("source".to_owned(), 10)])
        );
        assert_eq!(result.expires_ms, 8000);
        assert!(project(&state, &jobs, &peers, "sink", &jobs["sink"], 8000).is_none());
        jobs.get_mut("source").unwrap().desired = false;
        assert!(project(&state, &jobs, &peers, "sink", &jobs["sink"], 4000).is_none());
    }

    #[test]
    fn discovered_readers_use_only_static_paths_on_the_worker_origin() {
        let config =
            |domain, address| json!({"domain":domain,"output":[{"id":"out","address":address}]});
        let origin = "https://worker.example.test:8443";
        assert_eq!(
            discover_reader(
                &config("studio", "{fs:disk}/news live/index.m3u8"),
                "out",
                origin
            )
            .as_deref(),
            Some("https://worker.example.test:8443/studio/news%20live/index.m3u8")
        );
        assert_eq!(
            discover_reader(&config("studio", "{memfs}/index.m3u8"), "out", origin).as_deref(),
            Some("https://worker.example.test:8443/memfs/index.m3u8")
        );
        for path in [
            "{fs:disk}/../index.m3u8",
            "{fs:disk}/api/index.m3u8",
            "{fs:disk}/%2findex.m3u8",
            "{fs:disk}/{date}.m3u8",
            "{fs:disk}/index.m3u8|raw.ts",
            "/opt/output/index.m3u8",
            "{rtmp,name=out}",
            "{fs:archive}/index.m3u8",
        ] {
            assert!(
                discover_reader(&config("", path), "out", origin).is_none(),
                "{path}"
            );
        }
        assert!(
            discover_reader(
                &config("", "{diskfs}/index.m3u8"),
                "out",
                "http://worker.example.test"
            )
            .is_none()
        );
    }

    #[test]
    fn shared_readers_require_explicit_network_urls() {
        for invalid in [
            "/path/index.m3u8",
            "udp://10.0.0.1:1234",
            "http://media.localhost/index",
            "rtmp://127.0.0.1/live",
            "https://[::ffff:127.0.0.1]/live",
            "http://user:password@media.example.test/live",
            "https://media.example.test/live?token=abc",
            "https:media.example.test/live",
        ] {
            assert!(!reader_url(invalid), "{invalid}");
        }
        assert!(reader_url("https://media.example.test/live"));
        assert!(reader_url("rtmps://10.0.0.3/live/stream"));
    }
}
