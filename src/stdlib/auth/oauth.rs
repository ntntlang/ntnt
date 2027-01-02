use super::*;
mod transport;
use transport::Request;

pub(super) fn retired_browser_call(_: &[Value]) -> Result<Value> {
    Ok(Value::err(Value::String(
        "[auth] Request-less OAuth sign-in is retired; use request-aware browser routes when available".into(),
    )))
}

const NTNT_USER_AGENT: &str = concat!("NTNT/", env!("CARGO_PKG_VERSION"));

// ============================================================================
// SECTION 4: PKCE Support
// ============================================================================

/// Generate PKCE code verifier (43-128 character random string)
pub fn generate_pkce_verifier() -> String {
    let bytes: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes)
}

/// Generate PKCE code challenge from verifier (S256 method)
pub fn generate_pkce_challenge(verifier: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let hash = hasher.finalize();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash)
}

// ============================================================================
// SECTION 5: OIDC Discovery
// ============================================================================

/// Fetch OIDC discovery document from issuer
pub fn fetch_oidc_discovery(issuer: &str) -> Result<OidcDiscovery> {
    let discovery_url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );

    let json = transport::json("OIDC discovery", &discovery_url, Request::Discovery)?;

    let get_str = |key: &str| -> Option<String> {
        json.get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };

    let get_arr = |key: &str| -> Vec<String> {
        json.get(key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };

    Ok(OidcDiscovery {
        issuer: get_str("issuer").ok_or_else(|| {
            IntentError::runtime_error("[auth] Discovery missing issuer".to_string())
        })?,
        authorization_endpoint: get_str("authorization_endpoint").ok_or_else(|| {
            IntentError::runtime_error(
                "[auth] Discovery missing authorization_endpoint".to_string(),
            )
        })?,
        token_endpoint: get_str("token_endpoint").ok_or_else(|| {
            IntentError::runtime_error("[auth] Discovery missing token_endpoint".to_string())
        })?,
        userinfo_endpoint: get_str("userinfo_endpoint"),
        jwks_uri: get_str("jwks_uri").ok_or_else(|| {
            IntentError::runtime_error("[auth] Discovery missing jwks_uri".to_string())
        })?,
        scopes_supported: get_arr("scopes_supported"),
        response_types_supported: get_arr("response_types_supported"),
        token_endpoint_auth_methods_supported: get_arr("token_endpoint_auth_methods_supported"),
    })
}

// ============================================================================
// SECTION 6: OAuth Flow
// ============================================================================

/// Generate OAuth authorization URL
pub fn generate_auth_url(
    provider: &ProviderConfig,
    redirect_uri: &str,
    state: &str,
    nonce: Option<&str>,
    pkce_challenge: Option<&str>,
) -> String {
    let scopes = provider.scopes.join(" ");
    let mut url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}",
        provider.authorize_url,
        urlencoding::encode(&provider.client_id),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(&scopes),
        urlencoding::encode(state)
    );

    // Add nonce for OIDC
    if let Some(n) = nonce {
        url.push_str(&format!("&nonce={}", urlencoding::encode(n)));
    }

    // Add PKCE challenge
    if let Some(challenge) = pkce_challenge {
        url.push_str(&format!(
            "&code_challenge={}&code_challenge_method=S256",
            urlencoding::encode(challenge)
        ));
    }

    // Add extra params
    for (key, value) in &provider.extra_params {
        url.push_str(&format!(
            "&{}={}",
            urlencoding::encode(key),
            urlencoding::encode(value)
        ));
    }

    url
}

/// Exchange authorization code for tokens
pub fn exchange_code_for_tokens(
    provider: &ProviderConfig,
    code: &str,
    redirect_uri: &str,
    pkce_verifier: Option<&str>,
) -> Result<TokenResponse> {
    let mut params = vec![
        ("client_id", provider.client_id.as_str()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("grant_type", "authorization_code"),
    ];

    // Don't send client_secret for public clients (PKCE)
    if !provider.client_secret.is_empty() {
        params.push(("client_secret", provider.client_secret.as_str()));
    }

    // Add PKCE verifier
    if let Some(v) = pkce_verifier {
        params.push(("code_verifier", v));
    }

    token_request("Token exchange", &provider.token_url, &params)
}

fn token_request(
    operation: &'static str,
    endpoint: &str,
    params: &[(&str, &str)],
) -> Result<TokenResponse> {
    let json = transport::json(operation, endpoint, Request::Form(params))?;
    let access_token = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            IntentError::runtime_error(format!("[auth] {operation}: missing access_token"))
        })?;

    // Default expires_in to 1 hour if not provided (security: don't allow infinite-lived tokens)
    let expires_in = json
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .or(Some(3600)); // Default 1 hour

    Ok(TokenResponse {
        access_token,
        token_type: json
            .get("token_type")
            .and_then(|v| v.as_str())
            .unwrap_or("Bearer")
            .to_string(),
        expires_in,
        refresh_token: json
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        id_token: json
            .get("id_token")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        scope: json
            .get("scope")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

/// Refresh access token using refresh token
pub fn refresh_access_token(
    provider: &ProviderConfig,
    refresh_token: &str,
) -> Result<TokenResponse> {
    let params = [
        ("client_id", provider.client_id.as_str()),
        ("client_secret", provider.client_secret.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];

    token_request("Token refresh", &provider.token_url, &params)
}

/// Client credentials flow for M2M authentication
pub fn client_credentials_grant(
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    scopes: &[String],
) -> Result<TokenResponse> {
    let scope = scopes.join(" ");
    let params = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("grant_type", "client_credentials"),
        ("scope", &scope),
    ];

    Ok(TokenResponse {
        refresh_token: None,
        id_token: None,
        ..token_request("Client credentials grant", token_url, &params)?
    })
}

/// Decode ID token claims (without full signature verification)
pub fn decode_id_token(id_token: &str) -> Result<HashMap<String, Value>> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(IntentError::runtime_error(
            "[auth] Invalid ID token format".to_string(),
        ));
    }

    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| IntentError::runtime_error("[auth] ID token decode error"))?;

    let json: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|_| IntentError::runtime_error("[auth] ID token parse error"))?;

    json_to_value_map(&json)
}

/// Validate ID token claims (basic validation without signature verification)
pub fn validate_id_token_claims(
    claims: &HashMap<String, Value>,
    expected_issuer: Option<&str>,
    expected_audience: &str,
    expected_nonce: Option<&str>,
) -> Result<()> {
    // Validate issuer
    if let Some(expected_iss) = expected_issuer {
        let iss = claims
            .get("iss")
            .and_then(|v| {
                if let Value::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                IntentError::runtime_error("[auth] ID token missing issuer".to_string())
            })?;

        if iss != expected_iss {
            return Err(IntentError::runtime_error(
                "[auth] ID token issuer mismatch",
            ));
        }
    }

    // Validate audience
    let aud = claims.get("aud");
    let aud_valid = match aud {
        Some(Value::String(s)) => s == expected_audience,
        Some(Value::Array(arr)) => arr.iter().any(|v| {
            if let Value::String(s) = v {
                s == expected_audience
            } else {
                false
            }
        }),
        _ => false,
    };
    if !aud_valid {
        return Err(IntentError::runtime_error(
            "[auth] ID token audience mismatch".to_string(),
        ));
    }

    // Validate nonce using constant-time comparison to prevent timing attacks
    if let Some(expected_n) = expected_nonce {
        let nonce = claims
            .get("nonce")
            .and_then(|v| {
                if let Value::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                IntentError::runtime_error("[auth] ID token missing nonce".to_string())
            })?;

        if !constant_time_compare(nonce, expected_n) {
            return Err(IntentError::runtime_error(
                "[auth] ID token nonce mismatch (possible replay attack)".to_string(),
            ));
        }
    }

    // Validate expiry
    let exp = claims
        .get("exp")
        .and_then(|v| {
            if let Value::Int(i) = v {
                Some(*i)
            } else {
                None
            }
        })
        .ok_or_else(|| IntentError::runtime_error("[auth] ID token missing expiry".to_string()))?;

    let now = chrono::Utc::now().timestamp();
    if now > exp {
        return Err(IntentError::runtime_error(
            "[auth] ID token expired".to_string(),
        ));
    }

    Ok(())
}

/// Fetch user info from provider
pub fn fetch_userinfo(
    provider: &ProviderConfig,
    access_token: &str,
) -> Result<HashMap<String, Value>> {
    // Apple doesn't have a userinfo endpoint - user info is in the ID token
    if provider.userinfo_url.is_empty() {
        return Ok(HashMap::new());
    }

    let json = transport::json(
        "UserInfo",
        &provider.userinfo_url,
        Request::UserInfo(access_token),
    )?;

    json_to_value_map(&json)
}

/// Token introspection (RFC 7662)
pub fn introspect_token(
    introspection_url: &str,
    token: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<HashMap<String, Value>> {
    let params = [
        ("token", token),
        ("client_id", client_id),
        ("client_secret", client_secret),
    ];

    let json = transport::json(
        "Token introspection",
        introspection_url,
        Request::Form(&params),
    )?;

    json_to_value_map(&json)
}
