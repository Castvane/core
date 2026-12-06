use std::{path::Path, sync::Arc, time::Duration};

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use super::{Acme, Bundle, Certificates, Target};
use crate::{
    StartupError,
    cluster::{
        Cluster,
        public_tls::{Change, MAX_ENVELOPE},
        work::now_ms,
    },
};

pub(super) struct Issuer {
    cluster: Arc<Cluster>,
    profile: String,
    key: RandomizedNonceKey,
    reads: Semaphore,
}

pub(super) struct Attempt<'a> {
    issuer: &'a Issuer,
    epoch: u64,
}

impl Certificates {
    pub(super) async fn clustered(
        self: &Arc<Self>,
        options: Acme,
        cluster: Arc<Cluster>,
        stop: tokio_util::sync::CancellationToken,
    ) -> Result<(), StartupError> {
        let path = cluster.public_tls_key_path().await?.to_owned();
        let issuer = Arc::new(Issuer::new(cluster, &path, &options).await?);
        self.cluster
            .set(issuer.clone())
            .map_err(|_| "cluster public TLS already started")?;
        let resolver = self.clone();
        tokio::spawn(async move {
            let mut observed = 0;
            let mut renew_at = 0;
            let mut mismatch_logged = false;
            loop {
                if let Ok(state) = issuer.cluster.local().await {
                    if let Some(record) = state.public_tls.as_ref()
                        && record.profile != issuer.profile
                    {
                        if !mismatch_logged {
                            tracing::warn!(
                                "cluster public TLS requires the original domains, ACME directory and encryption key"
                            );
                            mismatch_logged = true;
                        }
                    } else {
                        let record = state.public_tls.as_ref();
                        if let Some(certificate) =
                            record.and_then(|record| record.certificate.as_ref())
                            && certificate.revision > observed
                        {
                            observed = certificate.revision;
                            match issuer.load_certificate(
                                &options,
                                &resolver,
                                &certificate.encrypted,
                            ) {
                                Ok(due) => renew_at = due,
                                Err(_) => tracing::warn!(
                                    "cluster public TLS certificate could not be loaded"
                                ),
                            }
                        }
                        if crate::engine::unix_now() >= renew_at
                            && record.is_none_or(|record| record.issuance_due(now_ms()))
                            && issuer.cluster.raft.current_leader().await == Some(issuer.cluster.id)
                            && let Ok(epoch) = issuer
                                .cluster
                                .acquire_public_tls(issuer.profile.clone())
                                .await
                        {
                            let attempt = Attempt {
                                issuer: &issuer,
                                epoch,
                            };
                            let result = tokio::select! {
                                biased;
                                _ = stop.cancelled() => break,
                                result = tokio::time::timeout(Duration::from_secs(160), options.issue(&resolver, Target::Cluster(&attempt))) => result,
                            };
                            if result.is_ok_and(|result| result.is_ok()) {
                                tracing::info!("cluster ACME certificate committed");
                            } else {
                                tracing::warn!("cluster ACME issuance or renewal failed");
                                let _ =
                                    issuer.cluster.change_public_tls(epoch, Change::Retry).await;
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        Ok(())
    }
}

impl Issuer {
    async fn new(cluster: Arc<Cluster>, path: &Path, config: &Acme) -> Result<Self, StartupError> {
        let key = Zeroizing::new(super::read(path, true).await?);
        let raw = std::str::from_utf8(&key)?.trim();
        if raw.len() != 64 || !raw.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(
                "public_tls_key must contain 32 random bytes as 64 hexadecimal characters".into(),
            );
        }
        let mut bytes = Zeroizing::new([0u8; 32]);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&raw[index * 2..index * 2 + 2], 16)?;
        }
        let key_id = URL_SAFE_NO_PAD.encode(Sha256::digest(bytes.as_slice()));
        let profile = URL_SAFE_NO_PAD.encode(Sha256::digest(serde_json::to_vec(&(
            "castvane-public-tls-v1",
            &cluster.name,
            &config.directory,
            &config.names,
            &key_id,
        ))?));
        let key = RandomizedNonceKey::new(&AES_256_GCM, bytes.as_slice())
            .map_err(|_| "invalid public TLS encryption key")?;
        Ok(Self {
            cluster,
            profile,
            key,
            reads: Semaphore::new(8),
        })
    }

    fn seal(&self, purpose: &str, data: &[u8]) -> Result<String, StartupError> {
        seal(&self.key, &format!("{}:{purpose}", self.profile), data)
    }

    fn open(&self, purpose: &str, data: &str) -> Result<Zeroizing<Vec<u8>>, StartupError> {
        open(&self.key, &format!("{}:{purpose}", self.profile), data)
    }

    fn load_certificate(
        &self,
        options: &Acme,
        resolver: &Certificates,
        encrypted: &str,
    ) -> Result<i64, StartupError> {
        let data = self.open("certificate", encrypted)?;
        let bundle: Bundle = serde_json::from_slice(&data)?;
        if bundle.directory != options.directory || bundle.names != options.names {
            return Err("cluster certificate profile mismatch".into());
        }
        let validated = resolver.validate(bundle.chain.as_bytes(), bundle.key.as_bytes())?;
        let expiry = validated.1;
        let lifetime = super::issued_lifetime(&validated.0, &options.names)?;
        resolver.install(validated)?;
        Ok(expiry.saturating_sub(options.renew_before.min(lifetime / 2)))
    }

    pub(super) async fn challenge(&self, token: &str) -> Option<String> {
        let _slot = self.reads.try_acquire().ok()?;
        // A follower might receive the CA request before applying the challenge.
        // The read fence rejects stale state and the retry allows replication to catch up.
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Ok(challenge) = self
                    .cluster
                    .public_tls_challenge(&self.profile, token)
                    .await
                {
                    return challenge;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .ok()
        .flatten()
    }
}

impl Attempt<'_> {
    pub(super) async fn account(&self) -> Result<Option<Zeroizing<Vec<u8>>>, StartupError> {
        let state = self
            .issuer
            .cluster
            .local()
            .await
            .map_err(|_| "cluster certificate state unavailable")?;
        let record = state
            .public_tls
            .as_ref()
            .filter(|record| record.profile == self.issuer.profile)
            .ok_or("cluster certificate profile unavailable")?;
        record
            .account
            .as_deref()
            .map(|value| self.issuer.open("account", value))
            .transpose()
    }

    pub(super) async fn save_account(&self, value: &[u8]) -> Result<(), StartupError> {
        self.write(Change::Account(self.issuer.seal("account", value)?))
            .await
    }

    pub(super) async fn advertise(&self, token: &str, response: &str) -> Result<(), StartupError> {
        self.write(Change::Challenge {
            token: token.to_owned(),
            response: response.to_owned(),
        })
        .await
    }

    pub(super) async fn complete(&self, data: &[u8]) -> Result<(), StartupError> {
        self.write(Change::Complete(self.issuer.seal("certificate", data)?))
            .await
    }

    async fn write(&self, change: Change) -> Result<(), StartupError> {
        self.issuer
            .cluster
            .change_public_tls(self.epoch, change)
            .await
            .map_err(|_| "cluster certificate write did not retain the issuance lease".into())
    }
}

fn seal(key: &RandomizedNonceKey, purpose: &str, value: &[u8]) -> Result<String, StartupError> {
    if value.len() > MAX_ENVELOPE / 2 {
        return Err("public TLS material exceeds size limit".into());
    }
    let mut buffer = Zeroizing::new(value.to_vec());
    let nonce = key
        .seal_in_place_append_tag(Aad::from(purpose), &mut *buffer)
        .map_err(|_| "public TLS encryption failed")?;
    let mut encrypted = nonce.as_ref().to_vec();
    encrypted.extend_from_slice(&buffer);
    Ok(URL_SAFE_NO_PAD.encode(encrypted))
}

fn open(
    key: &RandomizedNonceKey,
    purpose: &str,
    value: &str,
) -> Result<Zeroizing<Vec<u8>>, StartupError> {
    if value.len() > MAX_ENVELOPE {
        return Err("public TLS envelope exceeds size limit".into());
    }
    let mut buffer = Zeroizing::new(URL_SAFE_NO_PAD.decode(value)?);
    let (nonce, encrypted) = buffer
        .split_at_mut_checked(NONCE_LEN)
        .ok_or("invalid public TLS envelope")?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| "invalid public TLS nonce")?;
    let plaintext = key
        .open_in_place(nonce, Aad::from(purpose), encrypted)
        .map_err(|_| "public TLS envelope authentication failed")?;
    Ok(Zeroizing::new(plaintext.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_certificate_state_authenticates_the_profile_and_purpose() {
        let key = RandomizedNonceKey::new(&AES_256_GCM, &[9; 32]).unwrap();
        let first = seal(&key, "profile-a:account", b"private data").unwrap();
        assert_ne!(
            first,
            seal(&key, "profile-a:account", b"private data").unwrap()
        );
        assert_eq!(
            &*open(&key, "profile-a:account", &first).unwrap(),
            b"private data"
        );
        assert!(open(&key, "profile-b:account", &first).is_err());
        assert!(open(&key, "profile-a:certificate", &first).is_err());
        let mut tampered = URL_SAFE_NO_PAD.decode(first).unwrap();
        tampered[NONCE_LEN] ^= 1;
        assert!(open(&key, "profile-a:account", &URL_SAFE_NO_PAD.encode(tampered)).is_err());
    }
}
