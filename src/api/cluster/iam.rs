use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    response::IntoResponse,
};
use serde_json::{Value, json};

use super::{
    Actor, ApiError, App, Collection, Failure, Identity, Reply, StateArg, authorized, body,
    enabled,
    identity::{self, Change, Scope},
};
use crate::cluster::model::Action;

use crate::{
    cluster::model::{ClusterAccount, Data},
    iam::{Principal, Rule},
};

fn account_record(state: &Data, name: &str) -> Result<(u64, ClusterAccount), ApiError> {
    let record = state
        .get(Collection::Identity, name)
        .ok_or(Failure::Missing)?;
    Ok((
        record.revision,
        serde_json::from_value(record.value.clone())?,
    ))
}

fn read_users(
    state: &Data,
    actor: &Identity,
    scope: &Scope,
) -> Result<(Vec<Value>, i64), ApiError> {
    let mut users = Vec::new();
    let mut updated = 0;
    for (name, record) in state.records(Collection::Identity) {
        if actor.allows(&scope.domain, "iam", name, "read") {
            let item: ClusterAccount = serde_json::from_value(record.value.clone())?;
            updated = updated.max(item.account.updated_at);
            users.push(identity::scoped_view(
                actor,
                scope,
                &item.account,
                item.rules,
            ));
        }
    }
    Ok((users, updated))
}

pub(in crate::api) async fn users(
    State(app): StateArg,
    Extension(actor): Actor,
    scope: Scope,
) -> Reply {
    let state = enabled(&app)?.authenticated_state().await?;
    let (mut entries, _) = read_users(&state, &actor, &scope)?;
    let (record, settings) = super::super::read_settings(&app).await?;
    let bootstrap = &settings.api.auth.username;
    if record.password_hash.is_some() && actor.allows(&scope.domain, "iam", bootstrap, "read") {
        entries.insert(
            0,
            identity::scrubbed(bootstrap, None, Vec::new(), actor.administrator()),
        );
    }
    if actor.administrator() || actor.allows(&scope.domain, "iam", "$anon", "read") {
        entries.push(identity::scrubbed("$anon", None, Vec::new(), false));
    }
    Ok(Json(json!(entries)))
}

fn read_user(
    state: &Data,
    actor: &Identity,
    scope: &Scope,
    name: &str,
) -> Result<(Value, i64), ApiError> {
    if !actor.allows(&scope.domain, "iam", name, "read") {
        return Err(ApiError::forbidden("access denied"));
    }
    if name == "$anon" {
        return Ok((identity::scrubbed(name, None, Vec::new(), false), 0));
    }
    let (_, account) = account_record(state, name)?;
    Ok((
        identity::scoped_view(actor, scope, &account.account, account.rules),
        account.account.updated_at,
    ))
}

pub(in crate::api) async fn user_get(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(name): Path<String>,
    scope: Scope,
) -> Reply {
    if !actor.allows(&scope.domain, "iam", &name, "read") {
        return Err(ApiError::forbidden("access denied"));
    }
    let cluster = enabled(&app)?;
    let (record, settings) = super::super::read_settings(&app).await?;
    if name == settings.api.auth.username && record.password_hash.is_some() {
        return Ok(Json(identity::scrubbed(
            &name,
            None,
            Vec::new(),
            actor.administrator(),
        )));
    }
    let (view, _) = read_user(&cluster.authenticated_state().await?, &actor, &scope, &name)?;
    Ok(Json(view))
}

fn last_modified(body: Value, unix: i64) -> impl IntoResponse {
    let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix.max(0) as u64);
    (
        [(
            axum::http::header::LAST_MODIFIED,
            httpdate::fmt_http_date(timestamp),
        )],
        Json(body),
    )
}

pub(super) async fn stored_users(
    State(app): StateArg,
    Extension(actor): Actor,
    scope: Scope,
) -> Result<impl IntoResponse, ApiError> {
    let state = enabled(&app)?.authenticated_state().await?;
    let (users, modified) = read_users(&state, &actor, &scope)?;
    Ok(last_modified(json!(users), modified))
}

pub(super) async fn stored_user(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(name): Path<String>,
    scope: Scope,
) -> Result<impl IntoResponse, ApiError> {
    let state = enabled(&app)?.authenticated_state().await?;
    let (user, modified) = read_user(&state, &actor, &scope, &name)?;
    Ok(last_modified(user, modified))
}

fn policy_view(
    state: &Data,
    actor: &Identity,
    scope: &Scope,
) -> Result<(Vec<Value>, i64), ApiError> {
    let mut entries = Vec::new();
    let mut updated = 0;
    for (name, record) in state.records(Collection::Identity) {
        if !actor.allows(&scope.domain, "iam", name, "read") {
            continue;
        }
        let account: ClusterAccount = serde_json::from_value(record.value.clone())?;
        updated = updated.max(account.account.updated_at);
        for rule in account.rules {
            if actor.administrator()
                || rule.domain != "*" && actor.allows(&rule.domain, "iam", name, "read")
            {
                let mut value = serde_json::to_value(rule)?;
                value["name"] = json!(name);
                entries.push(value);
            }
        }
    }
    Ok((entries, updated))
}

pub(super) async fn policy_list(
    State(app): StateArg,
    Extension(actor): Actor,
    scope: Scope,
) -> Reply {
    let state = enabled(&app)?.authenticated_state().await?;
    let (entries, _) = policy_view(&state, &actor, &scope)?;
    Ok(Json(json!(entries)))
}

pub(super) async fn stored_policies(
    State(app): StateArg,
    Extension(actor): Actor,
    scope: Scope,
) -> Result<impl IntoResponse, ApiError> {
    let state = enabled(&app)?.authenticated_state().await?;
    let (entries, modified) = policy_view(&state, &actor, &scope)?;
    Ok(last_modified(json!(entries), modified))
}

pub(super) async fn iam_reload(State(app): StateArg, Extension(actor): Actor) -> Reply {
    // All requests already read committed IAM state. Check that the local replica
    // can serve that state before acknowledging a legacy reload call.
    let state = authorized(&app, &actor)?.authenticated_state().await?;
    for (name, _) in state.records(Collection::Identity) {
        let (_, account) = account_record(&state, name)?;
        Principal::from_account(account.account, account.rules)?;
    }
    Ok(Json(json!("OK")))
}

pub(super) async fn user_add(
    State(app): StateArg,
    Extension(actor): Actor,
    scope: Scope,
    data: Result<Json<Change>, JsonRejection>,
) -> Reply {
    change_user(&app, &actor, &scope, None, body(data)?).await
}

pub(super) async fn user_update(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(name): Path<String>,
    scope: Scope,
    data: Result<Json<Change>, JsonRejection>,
) -> Reply {
    change_user(&app, &actor, &scope, Some(name), body(data)?).await
}

// Bind authorization to the committed revision observed before evaluating the
// request. Raft checks that revision again even if leadership changes.
fn iam_writer(
    state: &Data,
    actor: &Identity,
) -> Result<(Identity, Option<(String, u64)>), ApiError> {
    let Identity::Managed(caller) = actor else {
        return Ok((actor.clone(), None));
    };
    let (revision, current) = account_record(state, &caller.name).map_err(|error| match error {
        ApiError::Http(StatusCode::NOT_FOUND, _) => super::super::invalid_token(),
        other => other,
    })?;
    let principal = Principal::from_account(current.account, current.rules)?
        .filter(|value| value.generation == caller.generation)
        .ok_or_else(super::super::invalid_token)?;
    Ok((
        Identity::Managed(principal),
        Some((caller.name.clone(), revision)),
    ))
}

pub(in crate::api) async fn change_user(
    app: &App,
    actor: &Identity,
    scope: &Scope,
    previous: Option<String>,
    input: Change,
) -> Reply {
    let cluster = enabled(app)?;
    let state = cluster.committed().await?;
    let (actor, fence) = iam_writer(&state, actor)?;
    let name = input.name_for(previous.as_deref());
    let source = previous.as_deref().unwrap_or(&name);
    identity::require_write(&actor, scope, source)?;
    identity::require_write(&actor, scope, &name)?;
    if !crate::iam::valid_name(&name) {
        return Err(ApiError::bad_request("invalid identity name"));
    }
    let bootstrap = super::super::read_settings(app).await?.1.api.auth.username;
    if name == bootstrap || source == bootstrap {
        return Err(ApiError::forbidden(
            "bootstrap administrator is managed through configuration",
        ));
    }
    let old = previous
        .as_ref()
        .map(|name| account_record(&state, name))
        .transpose()?;
    let (revision, old) = old.map_or((0, None), |(revision, row)| {
        (revision, Some((row.account, row.rules)))
    });
    if revision == 0 && state.get(Collection::Identity, &name).is_some() {
        return Err(Failure::Conflict.into());
    }
    let (account, rules) = identity::prepare_account(&actor, name.clone(), input, old).await?;
    let response = identity::scoped_view(&actor, scope, &account, rules.clone());
    cluster
        .write(Action::IdentityChange {
            previous: source.to_owned(),
            expected: revision,
            actor: fence,
            replacement: Some((
                name.clone(),
                serde_json::to_value(ClusterAccount { account, rules })?,
            )),
        })
        .await?;
    identity::replicated_audit(
        app,
        &actor,
        if previous.is_none() {
            "create"
        } else {
            "update"
        },
        &name,
    )
    .await;
    Ok(Json(response))
}

pub(in crate::api) async fn user_policies(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(name): Path<String>,
    scope: Scope,
    data: Result<Json<Vec<Rule>>, JsonRejection>,
) -> Reply {
    let cluster = enabled(&app)?;
    let state = cluster.committed().await?;
    let (actor, fence) = iam_writer(&state, &actor)?;
    identity::require_write(&actor, &scope, &name)?;
    let (revision, mut item) = account_record(&state, &name)?;
    identity::check_delegation(&actor, &name, item.account.administrator, &item.rules)?;
    let mut rules = body(data)?;
    identity::check_rules(&mut rules)?;
    identity::check_delegation(&actor, &name, item.account.administrator, &rules)?;
    item.account.updated_at = crate::engine::unix_now();
    let response = json!(rules);
    item.rules = rules;
    cluster
        .write(Action::IdentityChange {
            previous: name.clone(),
            expected: revision,
            actor: fence,
            replacement: Some((name.clone(), serde_json::to_value(item)?)),
        })
        .await?;
    identity::replicated_audit(&app, &actor, "policy", &name).await;
    Ok(Json(response))
}

pub(in crate::api) async fn user_remove(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(name): Path<String>,
    scope: Scope,
) -> Reply {
    let cluster = enabled(&app)?;
    let state = cluster.committed().await?;
    let (actor, fence) = iam_writer(&state, &actor)?;
    identity::require_write(&actor, &scope, &name)?;
    if name == super::super::read_settings(&app).await?.1.api.auth.username {
        return Err(ApiError::forbidden(
            "bootstrap administrator cannot be removed",
        ));
    }
    let (revision, item) = account_record(&state, &name)?;
    identity::check_delegation(&actor, &name, item.account.administrator, &item.rules)?;
    cluster
        .write(Action::IdentityChange {
            previous: name.clone(),
            expected: revision,
            actor: fence,
            replacement: None,
        })
        .await?;
    identity::replicated_audit(&app, &actor, "delete", &name).await;
    Ok(Json(json!("OK")))
}

pub(in crate::api) async fn user_revoke(
    State(app): StateArg,
    Extension(actor): Actor,
    Path(name): Path<String>,
) -> Reply {
    let cluster = authorized(&app, &actor)?;
    let state = cluster.committed().await?;
    let (actor, fence) = iam_writer(&state, &actor)?;
    if !actor.administrator() {
        return Err(ApiError::forbidden("access denied"));
    }
    let (revision, mut item) = account_record(&state, &name)?;
    item.account.generation = uuid::Uuid::new_v4().to_string();
    item.account.updated_at = crate::engine::unix_now();
    cluster
        .write(Action::IdentityChange {
            previous: name.clone(),
            expected: revision,
            actor: fence,
            replacement: Some((name.clone(), serde_json::to_value(item)?)),
        })
        .await?;
    identity::replicated_audit(&app, &actor, "revoke", &name).await;
    Ok(Json(json!("OK")))
}
