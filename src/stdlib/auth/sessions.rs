use super::storage::{
    active_auth_storage_backend, cleanup_expired_session_records,
    delete_all_session_records_for_user, delete_session_record, extend_session_record_expiry,
    get_refreshable_session_record, list_session_records_for_user, lookup_session,
    migrate_session_record, store_session_record, update_session_record_data,
    update_session_record_tokens, write_transient, SessionWriteError,
};
use super::*;

/// Compatibility entry point for Rust callers. Sign-in paths must check the
/// write result before giving the caller a session ID or cookie.
pub fn store_session(session: Session) {
    if let Err(error) = try_store_session(&session) {
        eprintln!("[auth] {error}");
    }
}

pub(super) fn try_store_session(session: &Session) -> std::result::Result<(), String> {
    write_transient(|backend| store_session_record(backend, session))
}

// Manual, staged and OAuth completions share the same storage decision. An
// unavailable old session is not proof there is nothing to rotate. `keep_data`
// carries the old session's data over to a new one for the same user.
pub(super) fn persist_for_request(
    req: &Value,
    mut session: Session,
    keep_data: bool,
) -> std::result::Result<(), SessionWriteError> {
    if let Some(old_id) = get_session_id_from_request(req) {
        let (existing, _) =
            try_session_for_request(&old_id).map_err(|_| SessionWriteError::Unavailable)?;
        if let Some(old) = existing {
            if old_id != session.id {
                if keep_data
                    && old.user_id == session.user_id
                    && session.data_json == "{}"
                    && old.data_json != "{}"
                {
                    session.data_json = old.data_json;
                }
                return migrate_session(&old_id, &session);
            }
        }
    }
    try_store_session(&session).map_err(|_| SessionWriteError::Unavailable)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SessionAccessEffect {
    Unchanged,
    ExpiryUpdated {
        expires_at: i64,
    },
    TokensRefreshed {
        expires_at: i64,
        refresh_rotated: bool,
    },
}

pub(super) fn get_session_for_request(id: &str) -> (Option<Session>, SessionAccessEffect) {
    try_session_for_request(id).unwrap_or((None, SessionAccessEffect::Unchanged))
}

pub(super) fn try_session_for_request(
    id: &str,
) -> std::result::Result<(Option<Session>, SessionAccessEffect), String> {
    let config = get_auth_config();
    let mut session = lookup_session(id)?;

    if let Some(active_session) = session.as_mut() {
        let mut effect = SessionAccessEffect::Unchanged;
        if let Some(config) = &config {
            let now = chrono::Utc::now().timestamp();
            let capped_expires_at = capped_session_expiry(now, active_session.created_at, config);
            if capped_expires_at <= now {
                delete_session_by_id(&active_session.id);
                return Ok((None, SessionAccessEffect::Unchanged));
            }
            effect = maybe_slide_session(active_session, config);
        }
        return Ok((session, effect));
    }

    if let Some(config) = &config {
        if config.store_tokens {
            let backend = active_auth_storage_backend();
            let result = get_refreshable_session_record(backend, id, config.refresh_ttl);
            let expired_session = if backend.uses_fallback() {
                result.ok().flatten()
            } else {
                backend.checked(result)?
            };

            if let Some(expired) = expired_session {
                if let Some(ref refresh_token) = expired.refresh_token {
                    if let Some(provider) =
                        config.providers.iter().find(|p| p.name == expired.provider)
                    {
                        match refresh_access_token(provider, refresh_token) {
                            Ok(tokens) => {
                                let now = chrono::Utc::now().timestamp();
                                let new_expires_at =
                                    capped_session_expiry(now, expired.created_at, config);

                                if new_expires_at <= now {
                                    delete_session_by_id(&expired.id);
                                    return Ok((None, SessionAccessEffect::Unchanged));
                                }

                                let rotated_refresh_token =
                                    tokens.refresh_token.as_ref().is_some_and(|new_rt| {
                                        expired.refresh_token.as_deref() != Some(new_rt.as_str())
                                    });

                                update_session_tokens(&expired.id, &tokens);
                                extend_session_expiry(&expired.id, new_expires_at);

                                if rotated_refresh_token {
                                    eprintln!(
                                        "[auth] Session {} auto-refreshed and rotated refresh token",
                                        &expired.id[..8]
                                    );
                                } else {
                                    eprintln!(
                                        "[auth] Session {} auto-refreshed via refresh token",
                                        &expired.id[..8]
                                    );
                                }

                                let mut refreshed = expired;
                                refreshed.access_token = Some(tokens.access_token);
                                refreshed.refresh_token = tokens
                                    .refresh_token
                                    .clone()
                                    .or_else(|| refreshed.refresh_token.clone());
                                refreshed.token_expires_at = tokens.expires_in.map(|e| now + e);
                                refreshed.expires_at = new_expires_at;
                                return Ok((
                                    Some(refreshed),
                                    SessionAccessEffect::TokensRefreshed {
                                        expires_at: new_expires_at,
                                        refresh_rotated: rotated_refresh_token,
                                    },
                                ));
                            }
                            Err(e) => {
                                eprintln!(
                                    "[auth] Auto-refresh failed for session {}: {}",
                                    &expired.id[..8],
                                    e
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    Ok((None, SessionAccessEffect::Unchanged))
}

/// Get session by ID
pub fn get_session_by_id(id: &str) -> Option<Session> {
    get_session_for_request(id).0
}

pub(super) fn capped_session_expiry(now: i64, created_at: i64, config: &AuthConfig) -> i64 {
    let sliding_target = now + config.session_ttl;
    match config.max_session_ttl {
        Some(max_session_ttl) => sliding_target.min(created_at + max_session_ttl),
        None => sliding_target,
    }
}

fn maybe_slide_session(session: &mut Session, config: &AuthConfig) -> SessionAccessEffect {
    let now = chrono::Utc::now().timestamp();
    let target_expires_at = capped_session_expiry(now, session.created_at, config);

    if session.expires_at > target_expires_at {
        if extend_session_record_expiry(&session.id, target_expires_at).is_ok() {
            session.expires_at = target_expires_at;
            return SessionAccessEffect::ExpiryUpdated {
                expires_at: target_expires_at,
            };
        }
        return SessionAccessEffect::Unchanged;
    }

    if !config.sliding_sessions {
        return SessionAccessEffect::Unchanged;
    }

    if target_expires_at <= session.expires_at {
        return SessionAccessEffect::Unchanged;
    }

    let remaining = session.expires_at - now;
    if remaining > config.refresh_throttle {
        return SessionAccessEffect::Unchanged;
    }

    if extend_session_record_expiry(&session.id, target_expires_at).is_ok() {
        session.expires_at = target_expires_at;
        SessionAccessEffect::ExpiryUpdated {
            expires_at: target_expires_at,
        }
    } else {
        SessionAccessEffect::Unchanged
    }
}

/// Extend a session's expires_at timestamp (used after successful refresh)
fn extend_session_expiry(id: &str, new_expires_at: i64) {
    let _ = extend_session_record_expiry(id, new_expires_at);
}

/// Update session tokens
pub fn update_session_tokens(id: &str, tokens: &TokenResponse) {
    let now = chrono::Utc::now().timestamp();
    let _ = update_session_record_tokens(id, tokens, now);
}

// Display JSON can turn errors into text and secrets into placeholders. A
// replacement must instead succeed in full before any backend sees it.
pub(super) fn update_session_data(id: &str, data: &Value) -> std::result::Result<(), String> {
    let json = session_json(data, crate::stdlib::kv::JSON_DEPTH)
        .map_err(|reason| format!("[auth] set_session(): {reason}"))?;
    update_session_record_data(id, &json.to_string())
}

fn session_json(
    value: &Value,
    remaining: usize,
) -> std::result::Result<serde_json::Value, &'static str> {
    use serde_json::Value as Json;

    let Some(value) =
        crate::stdlib::data::unpack(value).map_err(|_| "an Err is not session data")?
    else {
        return Ok(Json::Null);
    };
    let descend = || {
        remaining
            .checked_sub(1)
            .ok_or("session data exceeds the JSON nesting limit")
    };
    match value {
        Value::Bool(v) => Ok(Json::Bool(*v)),
        Value::Int(v) => Ok(Json::from(*v)),
        Value::Float(v) => serde_json::Number::from_f64(*v)
            .map(Json::Number)
            .ok_or("session numbers must be finite"),
        Value::String(v) => Ok(Json::String(v.clone())),
        Value::Array(items) => {
            let next = descend()?;
            let mut out = Vec::with_capacity(items.len());
            for item in items.iter() {
                out.push(session_json(item, next)?);
            }
            Ok(Json::Array(out))
        }
        Value::Map(fields) | Value::Struct { fields, .. } => {
            let next = descend()?;
            let mut out = serde_json::Map::new();
            for (key, item) in fields {
                out.insert(key.clone(), session_json(item, next)?);
            }
            // Check the stored shape, including IDs inside Some or Ok.
            if [
                "_kv_store_id",
                "_pg_connection_id",
                "_sqlite_connection_id",
                "_template_id",
                "_cache_id",
            ]
            .iter()
            .any(|key| out.get(*key).is_some_and(Json::is_i64))
                || out.get("_batch_id").is_some_and(Json::is_string)
            {
                return Err("a runtime handle is not session data");
            }
            // The session reader interprets this key specially only in first position.
            if out
                .keys()
                .next()
                .is_some_and(|k| k == "$serde_json::private::RawValue")
            {
                return Err("a session map begins with a reserved JSON key");
            }
            Ok(Json::Object(out))
        }
        Value::Secret(_) => Err("a secret is not session data"),
        _ => Err("expected only JSON data in the session map"),
    }
}

/// Delete session by ID
pub fn delete_session_by_id(id: &str) {
    let _ = delete_session_record(id);
    SESSION_STORE.lock().unwrap().delete_session(id);
}

pub(super) fn migrate_session(
    old_id: &str,
    new_session: &Session,
) -> std::result::Result<(), SessionWriteError> {
    let backend = active_auth_storage_backend();
    migrate_session_record(backend, old_id, new_session)?;

    let mut store = SESSION_STORE.lock().unwrap();
    let rotate_fallback = backend.uses_fallback() && store.get_session(old_id).is_some();
    store.delete_session(old_id);
    if rotate_fallback {
        store.set_session(new_session.clone());
    }
    Ok(())
}

pub(super) fn build_rotated_session(session_id: &str) -> std::result::Result<Session, String> {
    let mut session = try_session_for_request(session_id)?
        .0
        .ok_or("No active session".to_string())?;
    session.id = generate_session_id();
    session.csrf_token = uuid::Uuid::new_v4().to_string();
    Ok(session)
}

/// Cleanup expired sessions from the session store
/// Returns the number of sessions cleaned up
pub fn cleanup_expired_sessions() -> std::result::Result<u64, String> {
    let now = chrono::Utc::now().timestamp();
    cleanup_expired_session_records(now)
}

/// Get all sessions for a user
pub fn get_sessions_for_user(
    user_id: &str,
    current_session_id: Option<&str>,
) -> std::result::Result<Vec<SessionInfo>, String> {
    let now = chrono::Utc::now().timestamp();
    list_session_records_for_user(user_id, current_session_id, now)
}

/// Delete all sessions for a user, optionally keeping one session
/// Returns the number of sessions deleted
pub fn delete_all_sessions_for_user(
    user_id: &str,
    keep_session_id: Option<&str>,
) -> std::result::Result<u64, String> {
    delete_all_session_records_for_user(user_id, keep_session_id)
}
