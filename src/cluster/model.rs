use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_VALUE: usize = 32 * 1024;
pub const MAX_STATE: usize = 8 * 1024 * 1024;
pub(super) const OWNERSHIP_GRACE_MS: u64 = 3000;
const CANCELLATION_MARGIN_MS: u64 = 3000;
pub(super) const FAILURE_DOMAIN: &str = "failure_domain";

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Combined,
    Control,
    Worker,
}

impl Role {
    pub fn runs_media(self) -> bool {
        self != Self::Control
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Node {
    pub name: String,
    pub role: Role,
    pub zones: BTreeSet<String>,
    pub labels: BTreeMap<String, String>,
    pub hardware_encoders: BTreeSet<String>,
    pub draining: bool,
    pub disabled: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Capacity {
    pub cpu: u64,
    pub memory: u64,
    pub processes: u64,
    pub gpu_memory: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub gpu_sessions: BTreeMap<String, CodecSessions>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodecSessions {
    pub encode: u16,
    pub decode: u16,
}

pub(super) fn valid_gpu_sessions(devices: &BTreeMap<String, CodecSessions>) -> bool {
    devices.len() <= 16
        && devices.iter().all(|(id, sessions)| {
            id.len() <= 128
                && valid_key(id)
                && !id.chars().any(char::is_whitespace)
                && (sessions.encode != 0 || sessions.decode != 0)
                && sessions.encode <= 1024
                && sessions.decode <= 1024
        })
}

impl Capacity {
    pub fn reserve(&mut self, request: &Self) -> Option<()> {
        self.deduct(request, false)
    }

    fn charge_assignment(&mut self, request: &Self) -> Option<()> {
        self.deduct(request, true)
    }

    fn deduct(&mut self, request: &Self, assigned: bool) -> Option<()> {
        let cpu = self.cpu.checked_sub(request.cpu)?;
        let memory = self.memory.checked_sub(request.memory)?;
        let processes = self.processes.checked_sub(request.processes)?;
        let mut gpu_memory = self.gpu_memory.clone();
        for (device, required) in &request.gpu_memory {
            let available = gpu_memory.get_mut(device)?;
            *available = available.checked_sub(*required)?;
        }
        let mut gpu_sessions = self.gpu_sessions.clone();
        for (device, required) in &request.gpu_sessions {
            if assigned {
                // Existing leases still count on devices that report reduced capacity.
                // Missing devices must not stop unrelated jobs from using other resources.
                if let Some(available) = gpu_sessions.get_mut(device) {
                    available.encode = available.encode.saturating_sub(required.encode);
                    available.decode = available.decode.saturating_sub(required.decode);
                }
            } else {
                let available = gpu_sessions.get_mut(device)?;
                available.encode = available.encode.checked_sub(required.encode)?;
                available.decode = available.decode.checked_sub(required.decode)?;
            }
        }
        *self = Self {
            cpu,
            memory,
            processes,
            gpu_memory,
            gpu_sessions,
        };
        Some(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Observation {
    pub capacity: Capacity,
    pub cpu_pressure: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_pressure: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_pressure: Option<f64>,
    pub protocols: BTreeSet<String>,
    pub storage: BTreeSet<String>,
    pub encoders: BTreeSet<String>,
}

impl Observation {
    pub(super) fn pressures(&self) -> [Option<f64>; 3] {
        [self.cpu_pressure, self.memory_pressure, self.gpu_pressure]
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Requirements {
    pub capacity: Capacity,
    pub node: Option<u64>,
    pub preferred: Option<u64>,
    pub zone: String,
    pub labels: BTreeMap<String, String>,
    pub protocols: BTreeSet<String>,
    pub storage: BTreeSet<String>,
    pub encoders: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affinity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_domain_group: Option<String>,
}

impl Requirements {
    pub(crate) fn gpu_sessions_valid(&self) -> bool {
        valid_gpu_sessions(&self.capacity.gpu_sessions)
    }

    pub(crate) fn has_groups(&self) -> bool {
        self.affinity.is_some() || self.failure_domain_group.is_some()
    }

    pub(crate) fn groups_valid(&self) -> bool {
        self.affinity
            .iter()
            .chain(&self.failure_domain_group)
            .all(|name| {
                name.len() <= 128 && valid_key(name) && !name.chars().any(char::is_whitespace)
            })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Job {
    pub config: Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shared_outputs: BTreeMap<String, String>,
    #[serde(default)]
    pub requirements: Requirements,
    #[serde(default)]
    pub desired: bool,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
    #[serde(default)]
    pub assignment: Option<Assignment>,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub updated_at: i64,
}

impl Job {
    fn placement_zone(&self, zone_routing: bool) -> &str {
        if self.requirements.zone.is_empty() && zone_routing {
            self.config["zone"]
                .as_str()
                .filter(|zone| *zone != "$default")
                .unwrap_or_default()
        } else {
            &self.requirements.zone
        }
    }

    pub(crate) fn has_cluster_references(&self) -> bool {
        !self.shared_outputs.is_empty() || super::references::has_references(&self.config)
    }

    fn same_groups(&self, other: &Self) -> bool {
        self.requirements.affinity == other.requirements.affinity
            && self.requirements.failure_domain_group == other.requirements.failure_domain_group
            && (!self.requirements.has_groups() || self.config["domain"] == other.config["domain"])
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Assignment {
    pub node: u64,
    pub epoch: u64,
    pub expires_ms: u64,
    pub resources: Capacity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relocate_to: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Action {
    EnableZoneRouting,
    PublicTls(super::public_tls::Command),
    ConfigureReferences {
        key: String,
        value: Value,
        expected: u64,
    },
    Put {
        collection: Collection,
        key: String,
        value: Value,
        expected: Option<u64>,
    },
    Delete {
        collection: Collection,
        key: String,
        expected: Option<u64>,
    },
    IdentityChange {
        previous: String,
        expected: u64,
        actor: Option<(String, u64)>,
        replacement: Option<(String, Value)>,
    },
    Assign {
        key: String,
        revision: u64,
        node: u64,
        expires_ms: u64,
        now_ms: u64,
        capacity: Capacity,
    },
    Rebalance {
        key: String,
        revision: u64,
        destination: u64,
        now_ms: u64,
        cooldown_ms: u64,
    },
    CancelRelocation {
        key: String,
        revision: u64,
        epoch: u64,
        now_ms: u64,
    },
    Lock {
        key: String,
        owner: u64,
        token: Option<u64>,
        now_ms: u64,
        expires_ms: u64,
    },
    Unlock {
        key: String,
        owner: u64,
        token: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    Node,
    Process,
    Configuration,
    Identity,
    Policy,
    Zone,
    Alias,
    Kv,
    Certificate,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Command {
    pub version: u16,
    pub action: Action,
}

impl std::fmt::Display for Command {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, formatter)
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Command")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Applied {
    Updated(u64),
    Missing,
    Conflict,
    Invalid,
    InvalidReferences,
    Full,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Record {
    pub revision: u64,
    pub value: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Lease {
    pub owner: u64,
    pub token: u64,
    pub expires_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Data {
    pub collections: BTreeMap<Collection, BTreeMap<String, Record>>,
    pub locks: BTreeMap<String, Lease>,
    #[serde(default)]
    pub last_rebalance_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relocation_cancellation_used: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpu_sessions_used: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub process_references_used: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zone_routing: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public_tls_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_tls: Option<super::public_tls::Record>,
}

impl Data {
    pub(super) fn needs_zone_routing(&self) -> bool {
        !self.zone_routing
            && self.records(Collection::Process).any(|(_, record)| {
                record.value["config"]["zone"]
                    .as_str()
                    .is_some_and(|zone| !zone.is_empty() && zone != "$default")
                    && record.value["requirements"]["zone"]
                        .as_str()
                        .unwrap_or_default()
                        .is_empty()
            })
    }

    pub(crate) fn relocation_zone_allows(&self, job: &Job, id: u64) -> bool {
        let zone = job.placement_zone(true);
        !self.zone_routing
            || zone.is_empty()
            || self
                .get(Collection::Node, &id.to_string())
                .and_then(|record| serde_json::from_value::<Node>(record.value.clone()).ok())
                .is_some_and(|node| node.zones.contains(zone))
    }
    pub fn records(&self, collection: Collection) -> impl Iterator<Item = (&String, &Record)> {
        self.collections.get(&collection).into_iter().flatten()
    }

    pub fn get(&self, collection: Collection, key: &str) -> Option<&Record> {
        self.collections.get(&collection)?.get(key)
    }

    pub(super) fn uses_placement_groups(&self) -> bool {
        self.records(Collection::Process).any(|(_, record)| {
            let placement = &record.value["requirements"];
            placement["affinity"].is_string() || placement["failure_domain_group"].is_string()
        })
    }

    pub(super) fn node_has_assignment(&self, id: u64) -> bool {
        self.records(Collection::Process).any(|(_, record)| {
            let assignment = &record.value["assignment"];
            assignment["node"].as_u64() == Some(id)
                || assignment["relocate_to"].as_u64() == Some(id)
        })
    }

    pub(super) fn remaining_capacity(
        &self,
        key: &str,
        node: u64,
        job: &Job,
        capacity: &Capacity,
    ) -> Option<Capacity> {
        let mut free = capacity.clone();
        for (other_key, record) in self.records(Collection::Process) {
            if other_key != key
                && let Ok(other) = serde_json::from_value::<Job>(record.value.clone())
                && let Some(assignment) = other.assignment
                && assignment.node == node
            {
                free.charge_assignment(&assignment.resources)?;
            }
        }
        free.reserve(&job.requirements.capacity)?;
        Some(free)
    }

    pub(super) fn placement_allows(&self, key: &str, job: &Job, id: u64, now: u64) -> bool {
        self.placement_check(key, job, id, now, true)
    }

    pub(super) fn leased_placement_allows(&self, key: &str, job: &Job, id: u64, now: u64) -> bool {
        self.placement_check(key, job, id, now, false)
    }

    fn placement_check(&self, key: &str, job: &Job, id: u64, now: u64, require_pin: bool) -> bool {
        let Some(node) = self
            .get(Collection::Node, &id.to_string())
            .and_then(|record| serde_json::from_value::<Node>(record.value.clone()).ok())
        else {
            return false;
        };
        if !eligible(id, &node, job, require_pin, self.zone_routing) {
            return false;
        }
        let affinity_group = job.requirements.affinity.as_deref();
        let spread_group = job.requirements.failure_domain_group.as_deref();
        if affinity_group.is_none() && spread_group.is_none() {
            return true;
        }
        let failure_domain = node
            .labels
            .get(FAILURE_DOMAIN)
            .filter(|label| valid_key(label));
        if spread_group.is_some() && failure_domain.is_none() {
            return false;
        }
        let domain = job.config["domain"].as_str().unwrap_or_default();
        for (other, record) in self.records(Collection::Process) {
            if other == key
                || record.value["config"]["domain"]
                    .as_str()
                    .unwrap_or_default()
                    != domain
            {
                continue;
            }
            let requirements = &record.value["requirements"];
            let same_pipeline = affinity_group
                .is_some_and(|group| requirements["affinity"].as_str() == Some(group));
            let same_spread = spread_group
                .is_some_and(|group| requirements["failure_domain_group"].as_str() == Some(group));
            if !same_pipeline && !same_spread {
                continue;
            }
            let assignment = &record.value["assignment"];
            let expired = assignment["expires_ms"]
                .as_u64()
                .is_some_and(|expires| expires.saturating_add(OWNERSHIP_GRACE_MS) <= now);
            let active = assignment["node"].as_u64().filter(|_| !expired);
            let incoming = assignment["relocate_to"].as_u64();
            for other_id in active.into_iter().chain(incoming) {
                if same_pipeline && other_id != id {
                    return false;
                }
                if same_spread {
                    let other_domain = self
                        .get(Collection::Node, &other_id.to_string())
                        .and_then(|peer| peer.value["labels"][FAILURE_DOMAIN].as_str());
                    if other_domain.is_none_or(|other| {
                        !valid_key(other) || Some(other) == failure_domain.map(String::as_str)
                    }) {
                        return false;
                    }
                }
            }
        }
        true
    }

    pub fn apply(&mut self, revision: u64, command: &Command) -> Applied {
        if command.version != 1 {
            return Applied::Invalid;
        }
        // Even a rejected cancellation is a committed log entry older members cannot read.
        if matches!(command.action, Action::CancelRelocation { .. }) {
            self.relocation_cancellation_used = true;
        }
        if matches!(command.action, Action::ConfigureReferences { .. }) {
            self.process_references_used = true;
        }
        if matches!(command.action, Action::PublicTls(_)) {
            self.public_tls_used = true;
        }
        // Older members discard GPU session fields when replaying a process write.
        if let Action::Put {
            collection: Collection::Process,
            value,
            ..
        }
        | Action::ConfigureReferences { value, .. } = &command.action
            && value["requirements"]["capacity"]["gpu_sessions"]
                .as_object()
                .is_some_and(|devices| !devices.is_empty())
        {
            self.gpu_sessions_used = true;
        }
        let mut candidate = self.clone();
        let result = candidate.mutate(revision, &command.action);
        if matches!(result, Applied::Updated(_)) {
            if serde_json::to_vec(&candidate).map_or(true, |bytes| bytes.len() > MAX_STATE) {
                return Applied::Full;
            }
            *self = candidate;
        }
        result
    }

    fn mutate(&mut self, revision: u64, action: &Action) -> Applied {
        match action {
            Action::PublicTls(command) => {
                return super::public_tls::apply(&mut self.public_tls, revision, command);
            }
            Action::EnableZoneRouting => {
                self.zone_routing = true;
            }
            Action::ConfigureReferences {
                key,
                value,
                expected,
            } => {
                if self
                    .get(Collection::Process, key)
                    .map_or(0, |record| record.revision)
                    != *expected
                {
                    return Applied::Conflict;
                }
                let Ok(job) = serde_json::from_value::<Job>(value.clone()) else {
                    return Applied::Invalid;
                };
                if !super::references::valid_definition(self, key, &job) {
                    return Applied::InvalidReferences;
                }
                return self.mutate(
                    revision,
                    &Action::Put {
                        collection: Collection::Process,
                        key: key.clone(),
                        value: value.clone(),
                        expected: Some(*expected),
                    },
                );
            }
            Action::Put {
                collection,
                key,
                value,
                expected,
            } => {
                if !valid_key(key)
                    || serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > MAX_VALUE)
                {
                    return Applied::Invalid;
                }
                let old = self.get(*collection, key);
                if expected.is_some_and(|wanted| wanted != old.map_or(0, |record| record.revision))
                {
                    return Applied::Conflict;
                }
                let mut value = value.clone();
                if *collection == Collection::Process {
                    let Ok(mut job) = serde_json::from_value::<Job>(value) else {
                        return Applied::Invalid;
                    };
                    if !job.requirements.groups_valid() || !job.requirements.gpu_sessions_valid() {
                        return Applied::Invalid;
                    }
                    let configured_zone = job.config["zone"].as_str().unwrap_or_default();
                    if [configured_zone, job.requirements.zone.as_str()]
                        .into_iter()
                        .any(|zone| {
                            !zone.is_empty()
                                && zone != "$default"
                                && self.get(Collection::Zone, zone).is_none()
                        })
                    {
                        return Applied::Invalid;
                    }
                    job.requirements.capacity.processes = 1;
                    let previous = old.and_then(|record| {
                        serde_json::from_value::<Job>(record.value.clone()).ok()
                    });
                    if job.requirements.has_groups()
                        && let Some(id) = job.requirements.node
                        && previous.as_ref().is_none_or(|previous| {
                            previous.requirements.node != Some(id) || !job.same_groups(previous)
                        })
                        // Configuration writes have no clock. Keep all recorded reservations
                        // until the scheduler commits their release.
                        && !self.placement_allows(key, &job, id, 0)
                    {
                        return Applied::Conflict;
                    }
                    if let Some(previous) = previous {
                        if previous.assignment.is_some() && !job.same_groups(&previous) {
                            return Applied::Conflict;
                        }
                        if let Some(lease) = &previous.assignment
                            && job.requirements.capacity != previous.requirements.capacity
                            && lease.resources != job.requirements.capacity
                        {
                            return Applied::Conflict;
                        }
                        job.epoch = previous.epoch;
                        job.assignment = previous.assignment;
                    } else {
                        job.epoch = 0;
                        job.assignment = None;
                    }
                    let Ok(document) = serde_json::to_value(job) else {
                        return Applied::Invalid;
                    };
                    value = document;
                }
                if *collection == Collection::Node
                    && let Some(previous) = old
                    && previous.value["labels"][FAILURE_DOMAIN] != value["labels"][FAILURE_DOMAIN]
                    && (previous.value["draining"] != true
                        || key
                            .parse()
                            .ok()
                            .is_none_or(|id| self.node_has_assignment(id)))
                {
                    return Applied::Conflict;
                }
                let records = self.collections.entry(*collection).or_default();
                if records.len() >= 2048 && !records.contains_key(key) {
                    return Applied::Full;
                }
                records.insert(key.clone(), Record { revision, value });
            }
            Action::Delete {
                collection,
                key,
                expected,
            } => {
                let Some(record) = self.get(*collection, key) else {
                    return Applied::Missing;
                };
                if expected.is_some_and(|wanted| wanted != record.revision) {
                    return Applied::Conflict;
                }
                if *collection == Collection::Process
                    && serde_json::from_value::<Job>(record.value.clone())
                        .is_ok_and(|job| job.assignment.is_some())
                {
                    return Applied::Conflict;
                }
                if *collection == Collection::Zone
                    && (key == "$default"
                        || self.records(Collection::Process).any(|(_, record)| {
                            record.value["config"]["zone"] == *key
                                || record.value["requirements"]["zone"] == *key
                        }))
                {
                    return Applied::Conflict;
                }
                if let Some(records) = self.collections.get_mut(collection) {
                    records.remove(key);
                }
            }
            Action::IdentityChange {
                previous,
                expected,
                actor,
                replacement,
            } => {
                let current = |name| {
                    self.get(Collection::Identity, name)
                        .map_or(0, |row| row.revision)
                };
                if current(previous) != *expected
                    || actor
                        .as_ref()
                        .is_some_and(|(name, revision)| current(name) != *revision)
                {
                    return Applied::Conflict;
                }
                if let Some((name, value)) = replacement {
                    if *name != *previous && current(name) != 0 {
                        return Applied::Conflict;
                    }
                    if serde_json::from_value::<ClusterAccount>(value.clone())
                        .map_or(true, |user| user.account.name != *name)
                    {
                        return Applied::Invalid;
                    }
                    if name != previous {
                        let outcome = self.mutate(
                            revision,
                            &Action::Delete {
                                collection: Collection::Identity,
                                key: previous.clone(),
                                expected: Some(*expected),
                            },
                        );
                        if !matches!(outcome, Applied::Updated(_)) {
                            return outcome;
                        }
                    }
                    return self.mutate(
                        revision,
                        &Action::Put {
                            collection: Collection::Identity,
                            key: name.clone(),
                            value: value.clone(),
                            expected: Some(if name == previous { *expected } else { 0 }),
                        },
                    );
                }
                return self.mutate(
                    revision,
                    &Action::Delete {
                        collection: Collection::Identity,
                        key: previous.clone(),
                        expected: Some(*expected),
                    },
                );
            }
            Action::Assign {
                key,
                revision: current,
                node,
                expires_ms,
                now_ms,
                capacity,
            } => {
                let Some(record) = self.get(Collection::Process, key) else {
                    return Applied::Missing;
                };
                let Ok(mut job) = serde_json::from_value::<Job>(record.value.clone()) else {
                    return Applied::Invalid;
                };
                if record.revision != *current
                    || *node != 0
                        && (!job.desired || *expires_ms <= *now_ms || expires_ms - now_ms > 30_000)
                {
                    return Applied::Conflict;
                }
                let same = job
                    .assignment
                    .as_ref()
                    .is_some_and(|old| old.node == *node && old.expires_ms > *now_ms);
                if same
                    && job.assignment.as_ref().is_some_and(|current| {
                        current.relocate_to.is_some() || *expires_ms <= current.expires_ms
                    })
                {
                    return Applied::Conflict;
                }
                if !same
                    && job.assignment.as_ref().is_some_and(|old| {
                        old.expires_ms.saturating_add(OWNERSHIP_GRACE_MS) > *now_ms
                    })
                {
                    return Applied::Conflict;
                }
                if *node == 0 {
                    job.assignment = None;
                } else {
                    if self.get(Collection::Node, &node.to_string()).is_none() {
                        return Applied::Missing;
                    }
                    if !self.placement_allows(key, &job, *node, *now_ms) {
                        return Applied::Conflict;
                    }
                    if self
                        .remaining_capacity(key, *node, &job, capacity)
                        .is_none()
                    {
                        return Applied::Conflict;
                    }
                    if !same {
                        job.epoch = revision;
                    }
                    job.assignment = Some(Assignment {
                        node: *node,
                        epoch: job.epoch,
                        expires_ms: *expires_ms,
                        resources: job.requirements.capacity.clone(),
                        relocate_to: None,
                    });
                }
                let Ok(value) = serde_json::to_value(job) else {
                    return Applied::Invalid;
                };
                self.collections
                    .entry(Collection::Process)
                    .or_default()
                    .insert(
                        key.clone(),
                        Record {
                            revision: *current,
                            value,
                        },
                    );
            }
            Action::Rebalance {
                key,
                revision: current,
                destination,
                now_ms,
                cooldown_ms,
            } => {
                if self.last_rebalance_ms.saturating_add(*cooldown_ms) > *now_ms
                    || self
                        .records(Collection::Process)
                        .any(|(_, record)| !record.value["assignment"]["relocate_to"].is_null())
                {
                    return Applied::Conflict;
                }
                let Some(record) = self.get(Collection::Process, key) else {
                    return Applied::Missing;
                };
                let Ok(mut job) = serde_json::from_value::<Job>(record.value.clone()) else {
                    return Applied::Invalid;
                };
                if (job.requirements.has_groups() || self.zone_routing)
                    && !self.placement_allows(key, &job, *destination, *now_ms)
                {
                    return Applied::Conflict;
                }
                let Some(assignment) = &mut job.assignment else {
                    return Applied::Conflict;
                };
                if record.revision != *current
                    || !job.desired
                    || job.requirements.node.is_some()
                    || assignment.node == *destination
                    || assignment.expires_ms <= *now_ms
                {
                    return Applied::Conflict;
                }
                assignment.relocate_to = Some(*destination);
                let Ok(value) = serde_json::to_value(job) else {
                    return Applied::Invalid;
                };
                self.collections
                    .entry(Collection::Process)
                    .or_default()
                    .insert(key.clone(), Record { revision, value });
                self.last_rebalance_ms = *now_ms;
            }
            Action::CancelRelocation {
                key,
                revision: expected,
                epoch,
                now_ms,
            } => {
                let Some(record) = self.get(Collection::Process, key) else {
                    return Applied::Missing;
                };
                let Ok(mut job) = serde_json::from_value::<Job>(record.value.clone()) else {
                    return Applied::Invalid;
                };
                let Some(assignment) = &mut job.assignment else {
                    return Applied::Conflict;
                };
                let source = assignment.node;
                let manual = job.requirements.node.is_some_and(|target| target != source);
                if record.revision != *expected
                    || assignment.epoch != *epoch
                    || !job.desired
                    || assignment.expires_ms <= now_ms.saturating_add(CANCELLATION_MARGIN_MS)
                    || (!manual && assignment.relocate_to.is_none())
                {
                    return Applied::Conflict;
                }
                if manual {
                    job.requirements.node = None;
                }
                assignment.relocate_to = None;
                if !self.placement_allows(key, &job, source, *now_ms) {
                    return Applied::Conflict;
                }
                job.updated_at = (*now_ms / 1000).try_into().unwrap_or(i64::MAX);
                let Ok(value) = serde_json::to_value(job) else {
                    return Applied::Invalid;
                };
                self.collections
                    .entry(Collection::Process)
                    .or_default()
                    .insert(key.clone(), Record { revision, value });
            }
            Action::Lock {
                key,
                owner,
                token,
                now_ms,
                expires_ms,
            } => {
                if !valid_key(key)
                    || *owner == 0
                    || *expires_ms <= *now_ms
                    || expires_ms - now_ms > 300_000
                {
                    return Applied::Invalid;
                }
                let existing = self.locks.get(key);
                let fencing = match (existing, token) {
                    (Some(held), Some(token))
                        if held.token == *token
                            && held.owner == *owner
                            && held.expires_ms > *now_ms =>
                    {
                        *token
                    }
                    (_, Some(_)) => return Applied::Conflict,
                    (Some(held), None) if held.expires_ms > *now_ms => return Applied::Conflict,
                    _ => revision,
                };
                if self.locks.len() >= 2048 && !self.locks.contains_key(key) {
                    self.locks.retain(|_, lease| lease.expires_ms > *now_ms);
                    if self.locks.len() >= 2048 {
                        return Applied::Full;
                    }
                }
                self.locks.insert(
                    key.clone(),
                    Lease {
                        owner: *owner,
                        token: fencing,
                        expires_ms: *expires_ms,
                    },
                );
                return Applied::Updated(fencing);
            }
            Action::Unlock { key, owner, token } => {
                let Some(lease) = self.locks.get(key) else {
                    return Applied::Missing;
                };
                if lease.owner != *owner || lease.token != *token {
                    return Applied::Conflict;
                }
                self.locks.remove(key);
            }
        }
        Applied::Updated(revision)
    }
}

fn eligible(id: u64, node: &Node, job: &Job, require_pin: bool, zone_routing: bool) -> bool {
    let request = &job.requirements;
    let zone = job.placement_zone(zone_routing);
    node.role.runs_media()
        && !node.disabled
        && !node.draining
        && (!require_pin || request.node.is_none_or(|required| required == id))
        && (zone.is_empty() || node.zones.contains(zone))
        && request
            .labels
            .iter()
            .all(|(key, value)| node.labels.get(key) == Some(value))
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 256 && !key.chars().any(char::is_control)
}

#[derive(Serialize, Deserialize)]
pub struct ClusterAccount {
    pub account: crate::iam::Account,
    pub rules: Vec<crate::iam::Rule>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(data: &mut Data, index: u64, action: Action) -> Applied {
        data.apply(index, &Command { version: 1, action })
    }

    #[test]
    fn legacy_process_zones_filter_placement_unless_overridden() {
        let west = Node {
            zones: BTreeSet::from(["west".into()]),
            ..Node::default()
        };
        let east = Node {
            zones: BTreeSet::from(["east".into()]),
            ..Node::default()
        };
        let mut job: Job =
            serde_json::from_value(serde_json::json!({"config":{"zone":"west"}})).unwrap();
        assert!(eligible(2, &east, &job, true, false));
        assert!(eligible(1, &west, &job, true, true));
        assert!(!eligible(2, &east, &job, true, true));
        job.requirements.zone = "east".into();
        assert!(!eligible(1, &west, &job, false, false));
        assert!(!eligible(1, &west, &job, false, true));
        assert!(eligible(2, &east, &job, false, true));
        job.requirements.zone.clear();
        job.config["zone"] = "$default".into();
        assert!(eligible(1, &west, &job, true, true));
        assert!(eligible(2, &east, &job, true, true));

        let mut state: Data = serde_json::from_str(r#"{"collections":{},"locks":{}}"#).unwrap();
        assert!(!state.zone_routing);
        assert!(matches!(
            apply(&mut state, 1, Action::EnableZoneRouting),
            Applied::Updated(1)
        ));
        let restored: Data = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        assert!(restored.zone_routing);
    }

    #[test]
    fn identity_change_rejects_stale_policy_and_renames_atomically() {
        let mut data = Data::default();
        let identity = |name: &str| {
            serde_json::json!({"account":{
                "name":name,"alias":"","password_hash":"","administrator":false,
                "active":true,"generation":"fixture","created_at":1,"updated_at":1
            },"rules":[]})
        };
        for (index, name) in [(1, "caller"), (2, "original"), (3, "occupied")] {
            assert!(matches!(
                apply(
                    &mut data,
                    index,
                    Action::Put {
                        collection: Collection::Identity,
                        key: name.into(),
                        value: identity(name),
                        expected: Some(0),
                    }
                ),
                Applied::Updated(_)
            ));
        }
        let rename = |destination: &str, actor_revision| Action::IdentityChange {
            previous: "original".into(),
            expected: 2,
            actor: Some(("caller".into(), actor_revision)),
            replacement: Some((destination.into(), identity(destination))),
        };
        assert!(matches!(
            apply(&mut data, 4, rename("replacement", 0)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut data, 5, rename("occupied", 1)),
            Applied::Conflict
        ));
        assert!(data.get(Collection::Identity, "original").is_some());
        assert!(matches!(
            apply(&mut data, 6, rename("replacement", 1)),
            Applied::Updated(6)
        ));
        assert!(data.get(Collection::Identity, "original").is_none());
        assert_eq!(
            data.get(Collection::Identity, "replacement")
                .unwrap()
                .revision,
            6
        );
    }

    #[test]
    fn placements_reserve_capacity_and_wait_for_the_previous_epoch() {
        let mut data = Data::default();
        for node in [1, 2] {
            assert!(matches!(
                apply(
                    &mut data,
                    node,
                    Action::Put {
                        collection: Collection::Node,
                        key: node.to_string(),
                        value: serde_json::to_value(Node::default()).unwrap(),
                        expected: Some(0)
                    }
                ),
                Applied::Updated(_)
            ));
        }
        for (index, key) in [(3, "first"), (4, "second")] {
            assert!(matches!(
                apply(
                    &mut data,
                    index,
                    Action::Put {
                        collection: Collection::Process,
                        key: key.into(),
                        value: serde_json::json!({
                            "config":{"id":key},"desired":true,"requirements":{"capacity":{"cpu":600}}
                        }),
                        expected: Some(0)
                    }
                ),
                Applied::Updated(_)
            ));
        }
        let capacity = Capacity {
            cpu: 1000,
            processes: 2,
            ..Capacity::default()
        };
        let assignment = |key: &str, revision, node, now| Action::Assign {
            key: key.into(),
            revision,
            node,
            now_ms: now,
            expires_ms: now + 10000,
            capacity: capacity.clone(),
        };
        assert!(matches!(
            apply(&mut data, 5, assignment("first", 3, 1, 1000)),
            Applied::Updated(5)
        ));
        assert!(matches!(
            apply(&mut data, 6, assignment("second", 4, 1, 1001)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut data, 7, assignment("first", 3, 2, 13999)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut data, 8, assignment("first", 3, 2, 14000)),
            Applied::Updated(8)
        ));
        assert_eq!(data.get(Collection::Process, "first").unwrap().revision, 3);
        assert_eq!(
            data.get(Collection::Process, "first").unwrap().value["assignment"]["epoch"],
            8
        );
        assert!(matches!(
            apply(&mut data, 9, assignment("first", 3, 1, 14001)),
            Applied::Conflict
        ));
    }

    #[test]
    fn placement_groups_are_enforced_by_committed_assignments() {
        let mut state = Data::default();
        let nodes = state.collections.entry(Collection::Node).or_default();
        for (id, labels) in [
            ("1", serde_json::json!({"failure_domain":"rack-a"})),
            ("2", serde_json::json!({"failure_domain":"rack-a"})),
            ("3", serde_json::json!({"failure_domain":"rack-b"})),
            ("4", serde_json::json!({})),
        ] {
            nodes.insert(
                id.into(),
                Record {
                    revision: 1,
                    value: serde_json::json!({"labels":labels}),
                },
            );
        }
        let processes = state.collections.entry(Collection::Process).or_default();
        for (key, domain, requirements) in [
            (
                "pipeline",
                "tenant",
                serde_json::json!({"affinity":"camera"}),
            ),
            (
                "encoder",
                "tenant",
                serde_json::json!({"affinity":"camera"}),
            ),
            (
                "independent",
                "other",
                serde_json::json!({"affinity":"camera"}),
            ),
            (
                "primary",
                "tenant",
                serde_json::json!({"failure_domain_group":"failover"}),
            ),
            (
                "backup",
                "tenant",
                serde_json::json!({"failure_domain_group":"failover"}),
            ),
        ] {
            processes.insert(key.into(), Record { revision: 1,
                value: serde_json::json!({"config":{"id":key,"domain":domain},"desired":true,"requirements":requirements}) });
        }
        let mut assign = |index, key: &str, node, now| {
            apply(
                &mut state,
                index,
                Action::Assign {
                    key: key.into(),
                    revision: 1,
                    node,
                    now_ms: now,
                    expires_ms: now + 8000,
                    capacity: Capacity {
                        processes: 8,
                        ..Capacity::default()
                    },
                },
            )
        };
        assert!(matches!(
            assign(2, "pipeline", 1, 1000),
            Applied::Updated(2)
        ));
        assert!(matches!(assign(3, "encoder", 2, 1000), Applied::Conflict));
        assert!(matches!(assign(4, "encoder", 1, 1000), Applied::Updated(4)));
        assert!(matches!(
            assign(5, "independent", 2, 1000),
            Applied::Updated(5)
        ));
        assert!(matches!(assign(6, "primary", 1, 1000), Applied::Updated(6)));
        assert!(matches!(assign(7, "backup", 2, 1000), Applied::Conflict));
        assert!(matches!(assign(8, "backup", 4, 1000), Applied::Conflict));
        assert!(matches!(assign(9, "backup", 2, 11_999), Applied::Conflict));
        assert!(matches!(
            assign(10, "backup", 3, 11_999),
            Applied::Updated(10)
        ));
        let backup: Job = serde_json::from_value(
            state
                .get(Collection::Process, "backup")
                .unwrap()
                .value
                .clone(),
        )
        .unwrap();
        let primary = state
            .collections
            .get_mut(&Collection::Process)
            .unwrap()
            .get_mut("primary")
            .unwrap();
        primary.value["assignment"]["relocate_to"] = 3.into();
        assert!(!state.placement_allows("backup", &backup, 3, 12_000));
        assert!(state.placement_allows("backup", &backup, 2, 12_000));
        let mut edited = state
            .get(Collection::Process, "pipeline")
            .unwrap()
            .value
            .clone();
        edited["requirements"]["affinity"] = "different".into();
        assert!(matches!(
            apply(
                &mut state,
                11,
                Action::Put {
                    collection: Collection::Process,
                    key: "pipeline".into(),
                    value: edited,
                    expected: Some(1),
                }
            ),
            Applied::Conflict
        ));
    }

    #[test]
    fn rebalance_records_one_destination_without_changing_current_ownership() {
        let mut state = Data::default();
        let processes = state.collections.entry(Collection::Process).or_default();
        for key in ["stream", "other"] {
            processes.insert(
                key.into(),
                Record {
                    revision: 1,
                    value: serde_json::json!({
                        "config":{"id":key},"desired":true,"assignment":{
                            "node":1,"epoch":10,"expires_ms":120_000,"resources":{}
                        }
                    }),
                },
            );
        }
        let move_to = |key: &str| Action::Rebalance {
            key: key.into(),
            revision: 1,
            destination: 2,
            now_ms: 110_000,
            cooldown_ms: 30_000,
        };
        assert!(matches!(
            apply(&mut state, 2, move_to("stream")),
            Applied::Updated(2)
        ));
        assert!(matches!(
            apply(&mut state, 3, move_to("other")),
            Applied::Conflict
        ));
        let entry = state.get(Collection::Process, "stream").unwrap();
        assert_eq!(entry.value["assignment"]["node"], 1);
        assert_eq!(entry.value["assignment"]["epoch"], 10);
        assert_eq!(entry.value["assignment"]["relocate_to"], 2);
    }

    #[test]
    fn cancellation_fences_stale_commands_and_preserves_the_source_lease() {
        for manual in [false, true] {
            let mut state = Data::default();
            state
                .collections
                .entry(Collection::Node)
                .or_default()
                .insert(
                    "1".into(),
                    Record {
                        revision: 1,
                        value: serde_json::json!({}),
                    },
                );
            state
                .collections
                .entry(Collection::Process)
                .or_default()
                .insert(
                    "stream".into(),
                    Record {
                        revision: 5,
                        value: serde_json::json!({
                            "config":{"id":"stream"},"desired":true,"epoch":10,
                            "requirements":{"node":manual.then_some(2)},
                            "assignment":{"node":1,"epoch":10,"expires_ms":120_000,
                                "resources":{"processes":1},"relocate_to":(!manual).then_some(2)}
                        }),
                    },
                );
            let job: Job = serde_json::from_value(
                state
                    .get(Collection::Process, "stream")
                    .unwrap()
                    .value
                    .clone(),
            )
            .unwrap();
            if manual {
                assert!(!state.placement_allows("stream", &job, 1, 115_000));
                assert!(state.leased_placement_allows("stream", &job, 1, 115_000));
            }
            let cancel = |revision, epoch, now_ms| Action::CancelRelocation {
                key: "stream".into(),
                revision,
                epoch,
                now_ms,
            };
            assert!(!state.relocation_cancellation_used);
            for action in [
                cancel(4, 10, 115_000),
                cancel(5, 9, 115_000),
                cancel(5, 10, 117_000),
            ] {
                assert!(matches!(apply(&mut state, 11, action), Applied::Conflict));
            }
            assert!(state.relocation_cancellation_used);
            assert!(matches!(
                apply(&mut state, 12, cancel(5, 10, 115_000)),
                Applied::Updated(12)
            ));
            let entry = state.get(Collection::Process, "stream").unwrap();
            assert_eq!(entry.value["assignment"]["node"], 1);
            assert_eq!(entry.value["assignment"]["epoch"], 10);
            assert_eq!(entry.value["assignment"]["expires_ms"], 120_000);
            assert_eq!(entry.value["assignment"]["resources"]["processes"], 1);
            assert!(entry.value["assignment"]["relocate_to"].is_null());
            assert!(entry.value["requirements"]["node"].is_null());
            assert!(state.relocation_cancellation_used);
            assert!(matches!(
                apply(&mut state, 13, cancel(12, 10, 115_000)),
                Applied::Conflict
            ));
            assert!(matches!(
                apply(
                    &mut state,
                    14,
                    Action::Assign {
                        key: "stream".into(),
                        revision: 12,
                        node: 1,
                        now_ms: 116_000,
                        expires_ms: 124_000,
                        capacity: Capacity {
                            processes: 1,
                            ..Capacity::default()
                        },
                    }
                ),
                Applied::Updated(14)
            ));
            assert_eq!(
                state.get(Collection::Process, "stream").unwrap().value["assignment"]["epoch"],
                10
            );
        }
    }

    #[test]
    fn gpu_reservation_requires_a_matching_device_without_partial_charges() {
        let mut available = Capacity {
            cpu: 1000,
            memory: 1024,
            processes: 2,
            gpu_memory: BTreeMap::from([("nvidia-test".into(), 128)]),
            ..Capacity::default()
        };
        let before = available.clone();
        let mut request = Capacity {
            cpu: 500,
            memory: 16,
            processes: 1,
            gpu_memory: BTreeMap::from([("intel-other".into(), 64)]),
            ..Capacity::default()
        };
        assert!(available.reserve(&request).is_none());
        assert_eq!(available, before);
        request.gpu_memory = BTreeMap::from([("nvidia-test".into(), 96)]);
        available.reserve(&request).unwrap();
        assert_eq!(available.gpu_memory["nvidia-test"], 32);
        assert!(available.reserve(&request).is_none());
    }

    #[test]
    fn codec_sessions_are_reserved_by_device_until_the_source_is_fenced() {
        let mut state = Data::default();
        let put = |collection, key: &str, value, expected| Action::Put {
            collection,
            key: key.into(),
            value,
            expected: Some(expected),
        };
        assert!(matches!(
            apply(
                &mut state,
                1,
                put(Collection::Node, "1", serde_json::json!({}), 0)
            ),
            Applied::Updated(1)
        ));
        let configuration = |id: &str, device: &str, encode, decode, desired| {
            serde_json::json!({
                "config":{"id":id},"desired":desired,"requirements":{"capacity":{
                    "gpu_sessions":{device:{"encode":encode,"decode":decode}}
                }}
            })
        };
        assert!(matches!(
            apply(
                &mut state,
                2,
                put(
                    Collection::Process,
                    "bad",
                    configuration("bad", "gpu-a", 1025, 0, true),
                    0
                )
            ),
            Applied::Invalid
        ));
        assert!(state.gpu_sessions_used);
        for (index, id, device, encode, decode) in [
            (2, "first", "gpu-a", 1, 0),
            (3, "second", "gpu-a", 1, 0),
            (4, "decode", "gpu-a", 0, 1),
            (5, "other", "gpu-b", 1, 0),
        ] {
            assert!(matches!(
                apply(
                    &mut state,
                    index,
                    put(
                        Collection::Process,
                        id,
                        configuration(id, device, encode, decode, true),
                        0
                    )
                ),
                Applied::Updated(_)
            ));
        }
        let capacity = Capacity {
            processes: 8,
            gpu_sessions: BTreeMap::from([
                (
                    "gpu-a".into(),
                    CodecSessions {
                        encode: 1,
                        decode: 1,
                    },
                ),
                (
                    "gpu-b".into(),
                    CodecSessions {
                        encode: 1,
                        decode: 0,
                    },
                ),
            ]),
            ..Capacity::default()
        };
        let assign = |key: &str, revision, node, now_ms| Action::Assign {
            key: key.into(),
            revision,
            node,
            now_ms,
            expires_ms: now_ms + 8000,
            capacity: capacity.clone(),
        };
        assert!(matches!(
            apply(&mut state, 6, assign("first", 2, 1, 1000)),
            Applied::Updated(6)
        ));
        assert!(matches!(
            apply(&mut state, 7, assign("second", 3, 1, 1000)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut state, 8, assign("decode", 4, 1, 1000)),
            Applied::Updated(8)
        ));
        assert!(matches!(
            apply(&mut state, 9, assign("other", 5, 1, 1000)),
            Applied::Updated(9)
        ));
        assert!(matches!(
            apply(&mut state, 10, assign("first", 2, 1, 3000)),
            Applied::Updated(10)
        ));
        let reservation = &state.get(Collection::Process, "first").unwrap().value["assignment"];
        assert_eq!(reservation["epoch"], 6);
        assert_eq!(
            reservation["resources"]["gpu_sessions"]["gpu-a"]["encode"],
            1
        );
        assert!(matches!(
            apply(
                &mut state,
                11,
                put(
                    Collection::Process,
                    "first",
                    configuration("first", "gpu-b", 1, 0, true),
                    2
                )
            ),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(
                &mut state,
                12,
                put(
                    Collection::Process,
                    "first",
                    configuration("first", "gpu-a", 1, 0, false),
                    2
                )
            ),
            Applied::Updated(12)
        ));
        assert!(matches!(
            apply(&mut state, 13, assign("first", 12, 0, 13_999)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut state, 14, assign("second", 3, 1, 13_999)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut state, 15, assign("first", 12, 0, 14_000)),
            Applied::Updated(15)
        ));
        assert!(matches!(
            apply(&mut state, 16, assign("second", 3, 1, 14_000)),
            Applied::Updated(16)
        ));
        let restored: Data = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(restored.gpu_sessions_used);
        assert_eq!(
            restored.get(Collection::Process, "second").unwrap().value["assignment"]["epoch"],
            16
        );
    }
}
