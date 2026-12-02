use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, State, rejection::JsonRejection},
    http::{StatusCode, request::Parts},
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{ApiError, read_settings};
use crate::{
    App,
    auth::{Identity, hash_password},
    iam::{Account, Effect, Iam, Rule, valid_name},
    state::validate_password,
};

type Reply = Result<Json<Value>, ApiError>;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/iam/me", get(current))
        .route("/iam/user", get(list).post(add))
        .route("/iam/user/{name}", get(get_user).put(update).delete(remove))
        .route("/iam/user/{name}/policy", put(policies))
        .route("/iam/user/{name}/revoke", put(revoke))
        .route("/iam/signing-key/rotate", put(rotate))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Scope {
    pub(super) domain: String,
}

impl<S: Send + Sync> FromRequestParts<S> for Scope {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let Query(scope) = Query::<Self>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::bad_request("invalid IAM domain query"))?;
        if scope.domain.len() > 128 || scope.domain.chars().any(char::is_control) {
            return Err(ApiError::bad_request("invalid IAM domain query"));
        }
        Ok(scope)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Change {
    name: Option<String>,
    alias: Option<String>,
    superuser: Option<bool>,
    active: Option<bool>,
    auth: InputAuth,
    policies: Option<Vec<Rule>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct InputAuth {
    api: InputApi,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct InputApi {
    userpass: String,
}

fn parse<T>(value: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    value
        .map(|Json(value)| value)
        .map_err(|_| ApiError::bad_request("invalid JSON"))
}

pub(super) fn scrubbed(
    name: &str,
    account: Option<&Account>,
    rules: Vec<Rule>,
    bootstrap: bool,
) -> Value {
    json!({
        "name":name, "alias": account.map_or("", |row| row.alias.as_str()),
        "created_at":account.map_or(0, |row| row.created_at), "updated_at":account.map_or(0, |row| row.updated_at),
        "superuser":bootstrap || account.is_some_and(|row| row.administrator),
        "active":bootstrap || account.is_some_and(|row| row.active),
        "auth":{"api":{"userpass":"","auth0":{"user":"","tenant":{"domain":"","audience":"","client_id":""}}},
                "services":{"basic":[],"token":[],"session":[]}},
        "policies":rules
    })
}

async fn current(State(app): State<Arc<App>>, Extension(actor): Extension<Identity>) -> Reply {
    if let Some(name) = actor.name() {
        let (account, rules) = if let Some(cluster) = &app.cluster {
            let item = cluster
                .identity(name)
                .await?
                .ok_or_else(super::invalid_token)?;
            (item.account, item.rules)
        } else {
            let account = app.iam.get(name).await?.ok_or_else(super::invalid_token)?;
            (account, app.iam.rules(name).await?)
        };
        let Identity::Managed(principal) = &actor else {
            return Err(super::invalid_token());
        };
        if !account.active || account.generation != principal.generation {
            return Err(super::invalid_token());
        }
        Ok(Json(scrubbed(name, Some(&account), rules, false)))
    } else {
        require_admin(&actor)?;
        let (_, settings) = read_settings(&app).await?;
        Ok(Json(scrubbed(
            &settings.api.auth.username,
            None,
            Vec::new(),
            true,
        )))
    }
}

async fn list(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    scope: Scope,
) -> Reply {
    if app.cluster.is_some() {
        return super::cluster::iam::users(State(app), Extension(actor), scope).await;
    }
    let (record, settings) = read_settings(&app).await?;
    let mut entries = Vec::new();
    if record.password_hash.is_some()
        && actor.allows(&scope.domain, "iam", &settings.api.auth.username, "read")
    {
        entries.push(scrubbed(
            &settings.api.auth.username,
            None,
            Vec::new(),
            actor.administrator(),
        ));
    }
    for account in app.iam.all().await? {
        if actor.allows(&scope.domain, "iam", &account.name, "read") {
            entries.push(user_view(&app, &actor, &scope, &account).await?);
        }
    }
    if actor.administrator() {
        entries.push(scrubbed("$anon", None, Vec::new(), false));
    }
    Ok(Json(json!(entries)))
}

async fn get_user(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    Path(name): Path<String>,
    scope: Scope,
) -> Reply {
    if app.cluster.is_some() {
        return super::cluster::iam::user_get(State(app), Extension(actor), Path(name), scope)
            .await;
    }
    if !actor.allows(&scope.domain, "iam", &name, "read") {
        return Err(ApiError::forbidden("access denied"));
    }
    let (record, settings) = read_settings(&app).await?;
    if name == settings.api.auth.username && record.password_hash.is_some() {
        return Ok(Json(scrubbed(
            &name,
            None,
            Vec::new(),
            actor.administrator(),
        )));
    }
    if name == "$anon" && actor.administrator() {
        return Ok(Json(scrubbed(&name, None, Vec::new(), false)));
    }
    let account = app.iam.get(&name).await?.ok_or_else(ApiError::not_found)?;
    Ok(Json(user_view(&app, &actor, &scope, &account).await?))
}

async fn user_view(
    app: &App,
    actor: &Identity,
    scope: &Scope,
    account: &Account,
) -> Result<Value, ApiError> {
    let rules = app.iam.rules(&account.name).await?;
    Ok(scoped_view(actor, scope, account, rules))
}

pub(super) fn scoped_view(
    actor: &Identity,
    scope: &Scope,
    account: &Account,
    rules: Vec<Rule>,
) -> Value {
    let rules = rules
        .into_iter()
        .filter(|rule| {
            actor.administrator()
                || rule.domain != "*" && actor.allows(&rule.domain, "iam", &account.name, "read")
        })
        .collect();
    let details = actor.name() == Some(account.name.as_str())
        || actor.allows(&scope.domain, "iam", &account.name, "write");
    scrubbed(&account.name, details.then_some(account), rules, false)
}

pub(super) fn require_write(actor: &Identity, scope: &Scope, name: &str) -> Result<(), ApiError> {
    if actor.allows(&scope.domain, "iam", name, "write") {
        Ok(())
    } else {
        Err(ApiError::forbidden("access denied"))
    }
}

pub(super) fn check_delegation(
    actor: &Identity,
    name: &str,
    administrator: bool,
    rules: &[Rule],
) -> Result<(), ApiError> {
    if actor.administrator() {
        return Ok(());
    }
    let Identity::Managed(principal) = actor else {
        return Err(ApiError::forbidden("access denied"));
    };
    // A delegate who can reset credentials can act as this identity. Check
    // both previous and proposed grants, including rules on other domains.
    if administrator
        || rules.iter().any(|rule| {
            rule.domain == "*"
                || !actor.allows(&rule.domain, "iam", name, "write")
                || (rule.effect == Effect::Allow
                    && !rule.types.iter().all(|kind| {
                        rule.actions.iter().all(|action| {
                            principal.permits_delegation(&rule.domain, kind, &rule.resource, action)
                        })
                    }))
        })
    {
        return Err(ApiError::forbidden(
            "identity or policy exceeds delegated permissions",
        ));
    }
    Ok(())
}

fn require_admin(actor: &Identity) -> Result<(), ApiError> {
    if actor.administrator() {
        Ok(())
    } else {
        Err(ApiError::forbidden("administrator access required"))
    }
}

pub(super) fn check_rules(rules: &mut [Rule]) -> Result<(), ApiError> {
    if rules.len() > 64 {
        return Err(ApiError::bad_request("too many policies"));
    }
    for rule in rules {
        rule.normalize().map_err(ApiError::bad_request)?;
    }
    Ok(())
}

async fn add(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    scope: Scope,
    input: Result<Json<Change>, JsonRejection>,
) -> Reply {
    change(&app, &actor, &scope, None, parse(input)?).await
}

async fn update(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    Path(name): Path<String>,
    scope: Scope,
    input: Result<Json<Change>, JsonRejection>,
) -> Reply {
    change(&app, &actor, &scope, Some(name), parse(input)?).await
}

async fn change(
    app: &App,
    actor: &Identity,
    scope: &Scope,
    previous: Option<String>,
    change: Change,
) -> Reply {
    if app.cluster.is_some() {
        return super::cluster::iam::change_user(app, actor, scope, previous, change).await;
    }
    let name = change.name_for(previous.as_deref());
    require_write(actor, scope, &name)?;
    if let Some(previous) = &previous {
        require_write(actor, scope, previous)?;
    }
    let settings = read_settings(app).await?.1;
    if !valid_name(&name) {
        return Err(ApiError::bad_request("invalid identity name"));
    }
    if name == settings.api.auth.username
        || previous.as_deref() == Some(&settings.api.auth.username)
    {
        return Err(ApiError::forbidden(
            "bootstrap administrator is managed through configuration",
        ));
    }
    let old = if let Some(previous) = &previous {
        let account = app
            .iam
            .get(previous)
            .await?
            .ok_or_else(ApiError::not_found)?;
        let rules = app.iam.rules(previous).await?;
        Some((account, rules))
    } else {
        None
    };
    let (account, rules) = prepare_account(actor, name.clone(), change, old).await?;
    let mut tx = app.store.write().await?;
    if let Some(previous) = previous.as_deref()
        && !(account.administrator && account.active)
    {
        ensure_administrator(&mut tx, previous).await?;
    }
    let existing: i64 = sqlx::query_scalar("SELECT count(*) FROM iam_identity WHERE name = ?")
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
    let replacing = previous.as_deref() == Some(name.as_str());
    if (!replacing && existing != 0) || !Iam::save(&mut tx, &account, previous.as_deref()).await? {
        return Err(ApiError::Http(
            StatusCode::CONFLICT,
            "identity already exists or changed",
        ));
    }
    if previous.is_none() {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM iam_identity")
            .fetch_one(&mut *tx)
            .await?;
        if count > 1024 {
            return Err(ApiError::Http(
                StatusCode::SERVICE_UNAVAILABLE,
                "identity capacity reached",
            ));
        }
    }
    Iam::replace_rules(&mut tx, &name, &rules).await?;
    audit(
        &mut tx,
        actor,
        if previous.is_none() {
            "create"
        } else {
            "update"
        },
        &name,
    )
    .await?;
    tx.commit().await?;
    app.ops.emit(
        "iam",
        if previous.is_none() {
            "create"
        } else {
            "update"
        },
        &name,
        "",
    );
    Ok(Json(scrubbed(&name, Some(&account), rules, false)))
}

impl Change {
    pub(super) fn name_for(&self, previous: Option<&str>) -> String {
        self.name
            .as_deref()
            .or(previous)
            .unwrap_or_default()
            .to_owned()
    }
}

pub(super) async fn prepare_account(
    actor: &Identity,
    name: String,
    change: Change,
    old: Option<(Account, Vec<Rule>)>,
) -> Result<(Account, Vec<Rule>), ApiError> {
    if change
        .alias
        .as_ref()
        .is_some_and(|alias| alias.len() > 128 || alias.chars().any(char::is_control))
    {
        return Err(ApiError::bad_request("invalid identity alias"));
    }
    let password = Zeroizing::new(change.auth.api.userpass);
    if !password.is_empty() || old.is_none() {
        validate_password(&password)
            .map_err(|_| ApiError::bad_request("password requires 12–1024 bytes"))?;
    }
    let now = crate::engine::unix_now();
    let (old, old_rules) = old.map_or((None, Vec::new()), |(old, rules)| (Some(old), rules));
    if let Some(previous) = &old {
        check_delegation(actor, &previous.name, previous.administrator, &old_rules)?;
    }
    let mut rules = change.policies.unwrap_or(old_rules);
    check_rules(&mut rules)?;
    check_delegation(actor, &name, change.superuser == Some(true), &rules)?;
    let previous_generation = old.as_ref().map(|row| row.generation.clone());
    let invalidate = !password.is_empty()
        || old.as_ref().is_none_or(|previous| previous.name != name)
        || change
            .active
            .zip(old.as_ref())
            .is_some_and(|(active, old)| active != old.active)
        || change
            .superuser
            .zip(old.as_ref())
            .is_some_and(|(admin, old)| admin != old.administrator);
    let hash = if password.is_empty() {
        old.as_ref()
            .ok_or_else(ApiError::not_found)?
            .password_hash
            .clone()
    } else {
        hash_password(password).await.map_err(ApiError::Internal)?
    };
    let account = Account {
        name: name.clone(),
        alias: change
            .alias
            .or_else(|| old.as_ref().map(|row| row.alias.clone()))
            .unwrap_or_default(),
        administrator: change
            .superuser
            .or_else(|| old.as_ref().map(|row| row.administrator))
            .unwrap_or(false),
        active: change
            .active
            .or_else(|| old.as_ref().map(|row| row.active))
            .unwrap_or(true),
        password_hash: hash,
        generation: previous_generation
            .filter(|_| !invalidate)
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        created_at: old.map_or(now, |row| row.created_at),
        updated_at: now,
    };
    Ok((account, rules))
}

async fn remove(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    Path(name): Path<String>,
    scope: Scope,
) -> Reply {
    if app.cluster.is_some() {
        return super::cluster::iam::user_remove(State(app), Extension(actor), Path(name), scope)
            .await;
    }
    require_write(&actor, &scope, &name)?;
    if name == read_settings(&app).await?.1.api.auth.username {
        return Err(ApiError::forbidden(
            "bootstrap administrator cannot be removed",
        ));
    }
    if !actor.administrator() {
        let account = app.iam.get(&name).await?.ok_or_else(ApiError::not_found)?;
        check_delegation(
            &actor,
            &name,
            account.administrator,
            &app.iam.rules(&name).await?,
        )?;
    }
    let mut tx = app.store.write().await?;
    ensure_administrator(&mut tx, &name).await?;
    if sqlx::query("DELETE FROM iam_identity WHERE name = ?")
        .bind(&name)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        != 1
    {
        return Err(ApiError::not_found());
    }
    audit(&mut tx, &actor, "delete", &name).await?;
    tx.commit().await?;
    app.ops.emit("iam", "delete", &name, "");
    Ok(Json(json!("OK")))
}

async fn revoke(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    Path(name): Path<String>,
) -> Reply {
    require_admin(&actor)?;
    let (record, settings) = read_settings(&app).await?;
    if app.cluster.is_some() && name != settings.api.auth.username {
        return super::cluster::iam::user_revoke(State(app), Extension(actor), Path(name)).await;
    }
    let mut tx = app.store.write().await?;
    if name == settings.api.auth.username {
        crate::persistence::Store::save_password(
            &mut tx,
            record
                .password_hash
                .as_deref()
                .ok_or_else(ApiError::not_found)?,
            &Uuid::new_v4().to_string(),
        )
        .await?;
    } else if !Iam::revoke(&mut tx, &name).await? {
        return Err(ApiError::not_found());
    }
    audit(&mut tx, &actor, "revoke", &name).await?;
    tx.commit().await?;
    app.ops.emit("iam", "revoke", &name, "");
    Ok(Json(json!("OK")))
}

async fn policies(
    State(app): State<Arc<App>>,
    Extension(actor): Extension<Identity>,
    Path(name): Path<String>,
    scope: Scope,
    input: Result<Json<Vec<Rule>>, JsonRejection>,
) -> Reply {
    if app.cluster.is_some() {
        return super::cluster::iam::user_policies(
            State(app),
            Extension(actor),
            Path(name),
            scope,
            input,
        )
        .await;
    }
    require_write(&actor, &scope, &name)?;
    let mut rules = parse(input)?;
    check_rules(&mut rules)?;
    let account = app.iam.get(&name).await?.ok_or_else(ApiError::not_found)?;
    if !actor.administrator() {
        check_delegation(
            &actor,
            &name,
            account.administrator,
            &app.iam.rules(&name).await?,
        )?;
        check_delegation(&actor, &name, account.administrator, &rules)?;
    }
    let mut tx = app.store.write().await?;
    Iam::replace_rules(&mut tx, &name, &rules).await?;
    audit(&mut tx, &actor, "policy", &name).await?;
    tx.commit().await?;
    app.ops.emit("iam", "policy", &name, "");
    Ok(Json(json!(rules)))
}

async fn ensure_administrator(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    name: &str,
) -> Result<(), ApiError> {
    let last: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM iam_identity WHERE name=? AND active AND administrator)
        AND NOT EXISTS(SELECT 1 FROM administrator)
        AND NOT EXISTS(SELECT 1 FROM iam_identity WHERE name<>? AND active AND administrator)",
    )
    .bind(name)
    .bind(name)
    .fetch_one(&mut **tx)
    .await?;
    if last {
        return Err(ApiError::forbidden(
            "final active administrator cannot be removed or deactivated",
        ));
    }
    Ok(())
}

async fn rotate(State(app): State<Arc<App>>, Extension(actor): Extension<Identity>) -> Reply {
    require_admin(&actor)?;
    if app.environment.signing_key_is_managed() {
        return Err(ApiError::validation(
            "api.auth.jwt.secret",
            "managed by environment",
        ));
    }
    let mut key = Zeroizing::new(vec![0u8; 32]);
    getrandom::fill(&mut key).map_err(|_| ApiError::Internal("signing key generation failed"))?;
    let mut tx = app.store.write().await?;
    sqlx::query("UPDATE signing_key SET secret = ? WHERE singleton = 1")
        .bind(key.as_slice())
        .execute(&mut *tx)
        .await?;
    audit(&mut tx, &actor, "rotate", "").await?;
    tx.commit().await?;
    app.auth.rotate(key.clone()).map_err(ApiError::Internal)?;
    app.media.sessions.rotate(key)?;
    app.ops.emit("iam", "rotate", "", "");
    Ok(Json(json!("OK")))
}

pub(super) async fn replicated_audit(
    app: &App,
    actor: &Identity,
    action: &'static str,
    name: &str,
) {
    // A local audit failure cannot roll back a committed Raft mutation.
    let result = async {
        let mut tx = app.store.write().await?;
        audit(&mut tx, actor, action, name).await?;
        tx.commit().await?;
        Ok::<(), ApiError>(())
    }
    .await;
    if result.is_err() {
        tracing::error!(
            action,
            "could not record committed cluster IAM mutation in local audit"
        );
    }
    app.ops.emit("iam", action, name, "");
}

async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    actor: &Identity,
    action: &str,
    resource: &str,
) -> Result<(), ApiError> {
    super::operations::record(
        tx,
        "iam",
        action,
        Some(actor.name().unwrap_or("$root")),
        Some(resource),
    )
    .await
}
