use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

use super::{
    Cluster, Failure, PlacementFeature,
    model::{Action, Applied, Lease},
    work::now_ms,
};

const LEASE_MS: u64 = 180_000;
pub(crate) const MAX_ENVELOPE: usize = 96 * 1024;
const MAX_CHALLENGES: usize = 10;

#[derive(Clone, Deserialize, Serialize)]
pub struct Record {
    pub profile: String,
    pub lease: Option<Lease>,
    pub account: Option<String>,
    pub certificate: Option<Certificate>,
    challenges: BTreeMap<String, String>,
    retry_at: u64,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Certificate {
    pub revision: u64,
    pub encrypted: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub enum Command {
    Acquire {
        profile: String,
        owner: u64,
        now: u64,
    },
    Change {
        epoch: u64,
        owner: u64,
        now: u64,
        change: Change,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub enum Change {
    Account(String),
    Challenge { token: String, response: String },
    Complete(String),
    Retry,
}

impl fmt::Debug for Record {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublicTlsRecord")
            .field(
                "certificate_revision",
                &self
                    .certificate
                    .as_ref()
                    .map(|certificate| certificate.revision),
            )
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublicTlsCommand")
            .finish_non_exhaustive()
    }
}

impl Record {
    pub fn issuance_due(&self, now: u64) -> bool {
        self.retry_at <= now
            && self
                .lease
                .as_ref()
                .is_none_or(|lease| lease.expires_ms <= now)
    }

    fn challenge(&self, token: &str, now: u64) -> Option<String> {
        (self.lease.as_ref()?.expires_ms > now)
            .then(|| self.challenges.get(token).cloned())
            .flatten()
    }
}

pub(crate) fn valid_token(token: &str) -> bool {
    (1..=128).contains(&token.len())
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn valid_envelope(value: &str) -> bool {
    (40..=MAX_ENVELOPE).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

pub(super) fn apply(record: &mut Option<Record>, revision: u64, command: &Command) -> Applied {
    match command {
        Command::Acquire {
            profile,
            owner,
            now,
        } => {
            if profile.len() != 43 || !valid_token(profile) || *owner == 0 {
                return Applied::Invalid;
            }
            let record = record.get_or_insert_with(|| Record {
                profile: profile.clone(),
                lease: None,
                account: None,
                certificate: None,
                challenges: BTreeMap::new(),
                retry_at: 0,
            });
            if record.profile != *profile || !record.issuance_due(*now) {
                return Applied::Conflict;
            }
            record.challenges.clear();
            record.lease = Some(Lease {
                owner: *owner,
                token: revision,
                expires_ms: now.saturating_add(LEASE_MS),
            });
        }
        Command::Change {
            epoch,
            owner,
            now,
            change,
        } => {
            let Some(record) = record else {
                return Applied::Missing;
            };
            if !record.lease.as_ref().is_some_and(|lease| {
                lease.owner == *owner && lease.token == *epoch && lease.expires_ms > *now
            }) {
                return Applied::Conflict;
            }
            match change {
                Change::Account(value) if valid_envelope(value) => {
                    if record.account.is_some() {
                        return Applied::Conflict;
                    }
                    record.account = Some(value.clone());
                }
                Change::Challenge { token, response }
                    if valid_token(token)
                        && response
                            .strip_prefix(token)
                            .and_then(|tail| tail.strip_prefix('.'))
                            .is_some_and(valid_token)
                        && (record.challenges.len() < MAX_CHALLENGES
                            || record.challenges.contains_key(token)) =>
                {
                    record.challenges.insert(token.clone(), response.clone());
                }
                Change::Complete(value) if valid_envelope(value) => {
                    record.certificate = Some(Certificate {
                        revision,
                        encrypted: value.clone(),
                    });
                    finish(record, now.saturating_add(60_000));
                }
                Change::Retry => finish(record, now.saturating_add(900_000)),
                _ => return Applied::Invalid,
            }
        }
    }
    Applied::Updated(revision)
}

fn finish(record: &mut Record, retry_at: u64) {
    record.challenges.clear();
    record.lease = None;
    record.retry_at = retry_at;
}

impl Cluster {
    pub async fn acquire_public_tls(&self, profile: String) -> Result<u64, Failure> {
        // Admission and first use share the topology lock. Once activated,
        // issuance needs a quorum even if other members are unavailable.
        let _topology = self.topology.try_lock().map_err(|_| Failure::Conflict)?;
        let state = self.committed().await?;
        if !state.public_tls_used {
            self.require_current_placement_feature(PlacementFeature::PublicTls)
                .await?;
        }
        self.write(Action::PublicTls(Command::Acquire {
            profile,
            owner: self.id,
            now: now_ms(),
        }))
        .await
    }

    pub async fn change_public_tls(&self, epoch: u64, change: Change) -> Result<(), Failure> {
        self.write(Action::PublicTls(Command::Change {
            epoch,
            owner: self.id,
            now: now_ms(),
            change,
        }))
        .await?;
        Ok(())
    }

    pub async fn public_tls_challenge(
        &self,
        profile: &str,
        token: &str,
    ) -> Result<Option<String>, Failure> {
        let state = self.authenticated_state().await?;
        Ok(state
            .public_tls
            .as_ref()
            .filter(|state| state.profile == profile)
            .and_then(|state| state.challenge(token, now_ms())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_issuer_cannot_publish_or_clear_successor_challenges() {
        let mut state = None;
        let acquire = |owner, now| Command::Acquire {
            profile: "a".repeat(43),
            owner,
            now,
        };
        assert!(matches!(
            apply(&mut state, 10, &acquire(1, 200)),
            Applied::Updated(10)
        ));
        assert!(matches!(
            apply(&mut state, 11, &acquire(2, 300)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(&mut state, 12, &acquire(2, LEASE_MS + 200)),
            Applied::Updated(12)
        ));
        let update = |owner, epoch, change| Command::Change {
            epoch,
            owner,
            now: LEASE_MS + 201,
            change,
        };
        let token = "test-token";
        assert!(matches!(
            apply(
                &mut state,
                13,
                &update(
                    2,
                    12,
                    Change::Challenge {
                        token: token.into(),
                        response: format!("{token}.proof")
                    }
                )
            ),
            Applied::Updated(13)
        ));
        assert!(matches!(
            apply(&mut state, 14, &update(1, 10, Change::Retry)),
            Applied::Conflict
        ));
        assert!(matches!(
            apply(
                &mut state,
                15,
                &update(1, 10, Change::Complete("x".repeat(40)))
            ),
            Applied::Conflict
        ));
        assert_eq!(
            state
                .as_ref()
                .unwrap()
                .challenge(token, LEASE_MS + 202)
                .as_deref(),
            Some("test-token.proof")
        );
        assert!(
            state
                .as_ref()
                .unwrap()
                .challenge(token, 2 * LEASE_MS + 200)
                .is_none()
        );
        assert!(matches!(
            apply(
                &mut state,
                16,
                &update(2, 12, Change::Complete("x".repeat(40)))
            ),
            Applied::Updated(16)
        ));
        assert!(state.as_ref().unwrap().challenges.is_empty());
        assert!(!state.as_ref().unwrap().issuance_due(LEASE_MS + 202));
    }
}
