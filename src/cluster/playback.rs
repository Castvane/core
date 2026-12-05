use serde::Deserialize;
use url::Url;

use super::{
    Cluster, Failure,
    model::{Assignment, Collection, Job, valid_key},
    references::discover_http,
    work::{WORKER_LEASE_MARGIN_MS, now_ms},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Route {
    process: String,
    output: String,
}

impl Route {
    pub(super) fn valid(&self, path: &str) -> bool {
        valid_key(&self.process)
            && valid_key(&self.output)
            && path.strip_prefix('/').is_some_and(|path| {
                !path.contains(['?', '#', '%', '{', '}'])
                    && !matches!(
                        path.split('/').next().unwrap_or_default(),
                        "api" | "ping" | "metrics" | "healthz" | "readyz"
                    )
                    && crate::media::storage::validate_relative_path(path).is_ok()
            })
    }
}

impl Cluster {
    pub(crate) fn has_playback_route(&self, path: &str) -> bool {
        self.playback_routes.contains_key(path)
    }

    pub(crate) async fn playback_redirect(&self, path: &str) -> Result<Option<Url>, Failure> {
        let route = self.playback_routes.get(path).ok_or(Failure::Missing)?;
        let _slot = self
            .playback_slots
            .try_acquire()
            .map_err(|_| Failure::Unavailable)?;
        let (job, lease) = self.running_playback(&route.process).await?;
        let origin = self.playback_origin(lease.node)?;
        let target = discover_http(&job.config, &route.output, origin).ok_or(Failure::Missing)?;
        let target = Url::parse(&target).map_err(|_| Failure::Invalid)?;
        let target_path = percent_encoding::percent_decode_str(target.path())
            .decode_utf8()
            .map_err(|_| Failure::Invalid)?;
        if lease.node == self.id && target_path == path {
            return Ok(None);
        }
        Ok(Some(target))
    }

    pub(crate) async fn playback_node(&self, id: &str) -> Result<(u64, u64, &str), Failure> {
        let (_, lease) = self.running_playback(id).await?;
        Ok((lease.node, lease.epoch, self.playback_origin(lease.node)?))
    }

    fn playback_origin(&self, node: u64) -> Result<&str, Failure> {
        self.peers
            .get(&node)
            .and_then(|peer| peer.playback_origin.as_deref())
            .ok_or(Failure::Missing)
    }

    async fn running_playback(&self, id: &str) -> Result<(Job, Assignment), Failure> {
        let state = self.authenticated_state().await?;
        let record = state.get(Collection::Process, id).ok_or(Failure::Missing)?;
        let job: Job =
            serde_json::from_value(record.value.clone()).map_err(|_| Failure::Unavailable)?;
        let lease = job.assignment.as_ref().ok_or(Failure::Unavailable)?;
        let now = now_ms();
        if !job.desired
            || lease.expires_ms <= now.saturating_add(WORKER_LEASE_MARGIN_MS)
            || !state.leased_placement_allows(id, &job, lease.node, now)
        {
            return Err(Failure::Unavailable);
        }
        let observed = self.report(lease.node).await.ok_or(Failure::Unavailable)?;
        if lease.expires_ms <= now_ms().saturating_add(WORKER_LEASE_MARGIN_MS)
            || observed
                .runtime
                .get(id)
                .is_none_or(|runtime| runtime.epoch != lease.epoch || runtime.state != "running")
        {
            return Err(Failure::Unavailable);
        }
        let lease = lease.clone();
        Ok((job, lease))
    }
}
