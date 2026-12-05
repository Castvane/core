use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{AlgorithmParameters, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

const MAX_TENANTS: usize = 16;
const MAX_BINDINGS: usize = 128;
const JWKS_LIMIT: usize = 128 * 1024;
const KEY_LIFETIME: Duration = Duration::from_secs(600);
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub enable: bool,
    pub tenants: Option<Vec<Tenant>>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Tenant {
    domain: String,
    audience: String,
    clientid: String,
    users: Option<Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    bindings: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Session {
    binding: String,
    pub expires_at: i64,
}

fn bounded(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && !value.chars().any(char::is_whitespace)
        && !value.chars().any(char::is_control)
}

impl Tenant {
    fn issuer(&self) -> String {
        format!("https://{}/", self.domain)
    }

    fn valid(&self) -> bool {
        self.domain.len() <= 253
            && self.domain.contains('.')
            && self.domain.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            && self.domain.bytes().any(|c| c.is_ascii_alphabetic())
            && !self.domain.bytes().any(|c| c.is_ascii_uppercase())
            && bounded(&self.audience, 512)
            && bounded(&self.clientid, 128)
            && self.users.iter().flatten().all(|user| bounded(user, 256))
            && self
                .bindings
                .iter()
                .all(|(sub, name)| bounded(sub, 256) && crate::iam::valid_name(name))
    }

    fn binding(&self, sub: &str, username: &str) -> String {
        let mut digest = Sha256::new();
        for field in [&self.domain, &self.audience, &self.clientid, sub, username] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        general_purpose::URL_SAFE_NO_PAD.encode(digest.finalize())
    }
}

struct Binding<'a> {
    tenant: &'a Tenant,
    subject: &'a str,
    username: &'a str,
}

impl Settings {
    pub(crate) fn read(value: Option<&Value>) -> Result<Self, ()> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let settings = value.as_object().ok_or(())?;
        let enable = match settings.get("enable") {
            None => false,
            Some(value) => value.as_bool().ok_or(())?,
        };
        let Some(tenants) = settings.get("tenants").filter(|value| !value.is_null()) else {
            return Ok(Self {
                enable,
                tenants: None,
            });
        };
        Ok(Self {
            enable,
            tenants: Some(read_tenants(tenants).map_err(|_| ())?),
        })
    }

    pub(crate) fn validate(&self, root: &str) -> bool {
        if !self.enable {
            return true;
        }
        let tenants = self.tenants.as_deref().unwrap_or_default();
        let bindings: Vec<_> = self.bindings(root).collect();
        let mut seen = BTreeSet::new();
        !tenants.is_empty()
            && tenants.len() <= MAX_TENANTS
            && tenants.iter().all(Tenant::valid)
            && tenants
                .iter()
                .map(|t| t.users.iter().flatten().count() + t.bindings.len())
                .sum::<usize>()
                <= MAX_BINDINGS
            && !bindings.is_empty()
            && !tenants
                .iter()
                .any(|t| t.bindings.values().any(|name| name == root))
            && bindings
                .iter()
                .all(|b| seen.insert((&b.tenant.domain, &b.tenant.clientid, b.subject)))
    }
    fn bindings<'a>(&'a self, root: &'a str) -> impl Iterator<Item = Binding<'a>> {
        self.tenants
            .iter()
            .filter(|_| self.enable)
            .flatten()
            .enumerate()
            .flat_map(move |(index, tenant)| {
                let admin = (index == 0)
                    .then(|| tenant.users.as_ref()?.first())
                    .flatten()
                    .map(|subject| Binding {
                        tenant,
                        subject,
                        username: root,
                    });
                admin
                    .into_iter()
                    .chain(
                        tenant
                            .bindings
                            .iter()
                            .map(move |(subject, username)| Binding {
                                tenant,
                                subject,
                                username,
                            }),
                    )
            })
    }

    pub(crate) fn discovery(&self) -> impl Iterator<Item = String> + '_ {
        self.tenants
            .iter()
            .filter(|_| self.enable)
            .flatten()
            .enumerate()
            .filter(|(index, tenant)| {
                !tenant.bindings.is_empty()
                    || (*index == 0 && tenant.users.as_ref().is_some_and(|users| !users.is_empty()))
            })
            .map(|(_, tenant)| {
                format!(
                    "auth0 domain={} audience={} clientid={}",
                    tenant.domain, tenant.audience, tenant.clientid
                )
            })
    }

    pub(crate) fn permits(&self, root: &str, username: &str, session: &Session) -> bool {
        session.expires_at > crate::engine::unix_now()
            && self.bindings(root).any(|b| {
                b.username == username && b.tenant.binding(b.subject, username) == session.binding
            })
    }
}

pub(crate) enum TenantConfigError {
    Type,
    Limit,
}

pub(crate) fn read_tenants(value: &Value) -> Result<Vec<Tenant>, TenantConfigError> {
    let tenants = value.as_array().ok_or(TenantConfigError::Type)?;
    if tenants.len() > MAX_TENANTS {
        return Err(TenantConfigError::Limit);
    }
    let mut remaining = MAX_BINDINGS;
    tenants
        .iter()
        .map(|value| {
            let tenant = value.as_object().ok_or(TenantConfigError::Type)?;
            let string = |field, limit| match tenant.get(field) {
                None => Ok(String::new()),
                Some(value) => config_text(value, limit),
            };
            let users = tenant
                .get("users")
                .filter(|value| !value.is_null())
                .map(|value| {
                    let users = value.as_array().ok_or(TenantConfigError::Type)?;
                    remaining = remaining
                        .checked_sub(users.len())
                        .ok_or(TenantConfigError::Limit)?;
                    users.iter().map(|user| config_text(user, 256)).collect()
                })
                .transpose()?;
            let bindings = tenant
                .get("bindings")
                .map(|value| {
                    let bindings = value.as_object().ok_or(TenantConfigError::Type)?;
                    remaining = remaining
                        .checked_sub(bindings.len())
                        .ok_or(TenantConfigError::Limit)?;
                    bindings
                        .iter()
                        .map(|(subject, name)| {
                            if subject.len() > 256 {
                                return Err(TenantConfigError::Limit);
                            }
                            Ok((subject.clone(), config_text(name, 128)?))
                        })
                        .collect()
                })
                .transpose()?
                .unwrap_or_default();
            Ok(Tenant {
                domain: string("domain", 253)?,
                audience: string("audience", 512)?,
                clientid: string("clientid", 128)?,
                users,
                bindings,
            })
        })
        .collect()
}

fn config_text(value: &Value, limit: usize) -> Result<String, TenantConfigError> {
    let value = value.as_str().ok_or(TenantConfigError::Type)?;
    if value.len() > limit {
        return Err(TenantConfigError::Limit);
    }
    Ok(value.to_owned())
}

pub(crate) fn parse_environment(value: &str) -> Result<Vec<Tenant>, &'static str> {
    let invalid = "invalid CORE_API_AUTH_AUTH0_TENANTS";
    if value.len() > 64 * 1024 {
        return Err(invalid);
    }
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let mut tenants = Vec::new();
    for entry in value.split(',') {
        let tenant = if entry.starts_with("auth0://") {
            let uri = url::Url::parse(entry).map_err(|_| invalid)?;
            if uri.password().is_some()
                || uri.port().is_some()
                || uri.fragment().is_some()
                || !matches!(uri.path(), "" | "/")
            {
                return Err(invalid);
            }
            let mut tenant = Tenant {
                domain: uri.host_str().ok_or(invalid)?.to_owned(),
                clientid: percent_encoding::percent_decode_str(uri.username())
                    .decode_utf8()
                    .map_err(|_| invalid)?
                    .into_owned(),
                ..Tenant::default()
            };
            for (name, value) in uri.query_pairs() {
                match name.as_ref() {
                    "aud" if tenant.audience.is_empty() => tenant.audience = value.into_owned(),
                    "user" => tenant
                        .users
                        .get_or_insert_with(Vec::new)
                        .push(value.into_owned()),
                    _ => return Err(invalid),
                }
            }
            tenant
        } else {
            let bytes = general_purpose::STANDARD
                .decode(entry)
                .map_err(|_| invalid)?;
            serde_json::from_slice(&bytes).map_err(|_| invalid)?
        };
        tenants.push(tenant);
        if tenants.len() > MAX_TENANTS {
            return Err(invalid);
        }
    }
    Ok(tenants)
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    exp: i64,
    iat: i64,
    azp: Option<String>,
    client_id: Option<String>,
    aud: Audience,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    fn contains(&self, audience: &str) -> bool {
        match self {
            Self::One(one) => one == audience,
            Self::Many(many) => many.iter().any(|one| one == audience),
        }
    }
}

impl Claims {
    fn matches(&self, binding: &Binding<'_>) -> bool {
        let tenant = binding.tenant;
        self.iss == tenant.issuer()
            && self.sub == binding.subject
            && self.aud.contains(&tenant.audience)
            && (self.azp.is_some() || self.client_id.is_some())
            && [&self.azp, &self.client_id]
                .into_iter()
                .flatten()
                .all(|id| id == &tenant.clientid)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Error {
    Invalid,
    Unavailable,
}

#[derive(Default)]
struct CachedKeys {
    keys: BTreeMap<String, DecodingKey>,
    fetched: Option<Instant>,
    attempted: Option<Instant>,
}

pub(crate) struct Verifier {
    client: reqwest::Client,
    issuers: Mutex<BTreeMap<String, Arc<Mutex<CachedKeys>>>>,
}

impl Verifier {
    pub(crate) fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()?;
        Ok(Self {
            client,
            issuers: Mutex::new(BTreeMap::new()),
        })
    }

    pub(crate) async fn exchange(
        &self,
        settings: &Settings,
        root: &str,
        token: &str,
    ) -> Result<(String, Session), Error> {
        if token.len() > 8192 {
            return Err(Error::Invalid);
        }
        let header = decode_header(token).map_err(|_| Error::Invalid)?;
        let kid = header
            .kid
            .as_deref()
            .filter(|kid| bounded(kid, 128))
            .ok_or(Error::Invalid)?;
        if header.alg != Algorithm::RS256 {
            return Err(Error::Invalid);
        }
        // Select among locally configured issuers only. Authorize after signature validation.
        let hints = jsonwebtoken::dangerous::insecure_decode::<Claims>(token)
            .map_err(|_| Error::Invalid)?
            .claims;
        let now = crate::engine::unix_now();
        if hints.iat > now || hints.exp <= now {
            return Err(Error::Invalid);
        }
        let binding = settings
            .bindings(root)
            .find(|binding| hints.matches(binding))
            .ok_or(Error::Invalid)?;
        let issuer = binding.tenant.issuer();
        let key = self.key(&issuer, kid).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.validate_nbf = true;
        validation.set_issuer(&[&issuer]);
        validation.set_audience(&[&binding.tenant.audience]);
        validation.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        let claims = decode::<Claims>(token, &key, &validation)
            .map_err(|_| Error::Invalid)?
            .claims;
        let now = crate::engine::unix_now();
        if !claims.matches(&binding) || claims.iat > now || claims.exp <= now {
            return Err(Error::Invalid);
        }
        Ok((
            binding.username.to_owned(),
            Session {
                binding: binding.tenant.binding(binding.subject, binding.username),
                expires_at: claims.exp,
            },
        ))
    }

    async fn key(&self, issuer: &str, kid: &str) -> Result<DecodingKey, Error> {
        let source = {
            let mut issuers = self.issuers.lock().await;
            if !issuers.contains_key(issuer) && issuers.len() >= MAX_TENANTS {
                // Configurations can change while the server is running.
                issuers.pop_first();
            }
            issuers.entry(issuer.to_owned()).or_default().clone()
        };
        let mut entry = source.lock().await;
        if entry
            .fetched
            .is_some_and(|fetched| fetched.elapsed() < KEY_LIFETIME)
            && let Some(key) = entry.keys.get(kid)
        {
            return Ok(key.clone());
        }
        if entry
            .attempted
            .is_some_and(|attempted| attempted.elapsed() < REFRESH_INTERVAL)
        {
            return Err(
                if entry
                    .fetched
                    .is_some_and(|fetched| fetched.elapsed() < KEY_LIFETIME)
                {
                    Error::Invalid
                } else {
                    Error::Unavailable
                },
            );
        }
        entry.attempted = Some(Instant::now());
        entry.keys = self.fetch(issuer).await?;
        entry.fetched = Some(Instant::now());
        entry.keys.get(kid).cloned().ok_or(Error::Invalid)
    }

    async fn fetch(&self, issuer: &str) -> Result<BTreeMap<String, DecodingKey>, Error> {
        let mut response = self
            .client
            .get(format!("{issuer}.well-known/jwks.json"))
            .send()
            .await
            .map_err(|_| Error::Unavailable)?
            .error_for_status()
            .map_err(|_| Error::Unavailable)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Unavailable)? {
            if bytes.len() + chunk.len() > JWKS_LIMIT {
                return Err(Error::Unavailable);
            }
            bytes.extend_from_slice(&chunk);
        }
        let jwks: JwkSet = serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
        if jwks.keys.len() > 32 {
            return Err(Error::Unavailable);
        }
        let mut keys = BTreeMap::new();
        for key in jwks.keys {
            if !matches!(key.algorithm, AlgorithmParameters::RSA(_))
                || key
                    .common
                    .public_key_use
                    .as_ref()
                    .is_some_and(|usage| *usage != PublicKeyUse::Signature)
                || key
                    .common
                    .key_algorithm
                    .is_some_and(|alg| alg != KeyAlgorithm::RS256)
                || key
                    .common
                    .key_operations
                    .as_ref()
                    .is_some_and(|ops| !ops.contains(&KeyOperations::Verify))
            {
                continue;
            }
            if let Some(kid) = key.common.key_id.as_deref().filter(|kid| bounded(kid, 128))
                && let Ok(public) = DecodingKey::from_jwk(&key)
                && keys.insert(kid.to_owned(), public).is_some()
            {
                return Err(Error::Unavailable);
            }
        }
        Ok(keys)
    }
}

#[cfg(test)]
mod tests;
