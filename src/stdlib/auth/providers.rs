use super::ProviderConfig;
use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use crate::stdlib::data::{setting, text_setting, unpack};
use std::collections::HashMap;

/// Built-in provider template (without credentials)
pub(super) struct BuiltinProvider {
    pub(super) name: &'static str,
    pub(super) authorize_url: &'static str,
    pub(super) token_url: &'static str,
    pub(super) userinfo_url: &'static str,
    pub(super) issuer: Option<&'static str>,
    pub(super) default_scopes: &'static [&'static str],
    pub(super) supports_oidc: bool,
    pub(super) supports_pkce: bool,
}

static BUILTIN_PROVIDERS: &[BuiltinProvider] = &[
    BuiltinProvider {
        name: "google",
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        userinfo_url: "https://www.googleapis.com/oauth2/v2/userinfo",
        issuer: Some("https://accounts.google.com"),
        default_scopes: &["openid", "email", "profile"],
        supports_oidc: true,
        supports_pkce: true,
    },
    BuiltinProvider {
        name: "github",
        authorize_url: "https://github.com/login/oauth/authorize",
        token_url: "https://github.com/login/oauth/access_token",
        userinfo_url: "https://api.github.com/user",
        issuer: None,
        default_scopes: &["read:user", "user:email"],
        supports_oidc: false,
        supports_pkce: false,
    },
    BuiltinProvider {
        name: "facebook",
        authorize_url: "https://www.facebook.com/v18.0/dialog/oauth",
        token_url: "https://graph.facebook.com/v18.0/oauth/access_token",
        userinfo_url: "https://graph.facebook.com/me?fields=id,name,email,picture",
        issuer: None,
        default_scopes: &["email", "public_profile"],
        supports_oidc: false,
        supports_pkce: true,
    },
    BuiltinProvider {
        name: "microsoft",
        authorize_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
        token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
        userinfo_url: "https://graph.microsoft.com/v1.0/me",
        issuer: Some("https://login.microsoftonline.com/common/v2.0"),
        default_scopes: &["openid", "email", "profile"],
        supports_oidc: true,
        supports_pkce: true,
    },
    BuiltinProvider {
        name: "discord",
        authorize_url: "https://discord.com/api/oauth2/authorize",
        token_url: "https://discord.com/api/oauth2/token",
        userinfo_url: "https://discord.com/api/users/@me",
        issuer: None,
        default_scopes: &["identify", "email"],
        supports_oidc: false,
        supports_pkce: true,
    },
    BuiltinProvider {
        name: "twitter",
        authorize_url: "https://twitter.com/i/oauth2/authorize",
        token_url: "https://api.twitter.com/2/oauth2/token",
        userinfo_url: "https://api.twitter.com/2/users/me?user.fields=profile_image_url",
        issuer: None,
        default_scopes: &["users.read", "tweet.read"],
        supports_oidc: false,
        supports_pkce: true,
    },
    BuiltinProvider {
        name: "linkedin",
        authorize_url: "https://www.linkedin.com/oauth/v2/authorization",
        token_url: "https://www.linkedin.com/oauth/v2/accessToken",
        userinfo_url: "https://api.linkedin.com/v2/userinfo",
        issuer: Some("https://www.linkedin.com"),
        default_scopes: &["openid", "profile", "email"],
        supports_oidc: true,
        supports_pkce: false,
    },
    BuiltinProvider {
        name: "apple",
        authorize_url: "https://appleid.apple.com/auth/authorize",
        token_url: "https://appleid.apple.com/auth/token",
        userinfo_url: "",
        issuer: Some("https://appleid.apple.com"),
        default_scopes: &["name", "email"],
        supports_oidc: true,
        supports_pkce: false,
    },
    BuiltinProvider {
        name: "okta",
        authorize_url: "",
        token_url: "",
        userinfo_url: "",
        issuer: None,
        default_scopes: &["openid", "email", "profile"],
        supports_oidc: true,
        supports_pkce: true,
    },
    BuiltinProvider {
        name: "auth0",
        authorize_url: "",
        token_url: "",
        userinfo_url: "",
        issuer: None,
        default_scopes: &["openid", "email", "profile"],
        supports_oidc: true,
        supports_pkce: true,
    },
];

pub(super) fn get_builtin_provider(name: &str) -> Option<&'static BuiltinProvider> {
    BUILTIN_PROVIDERS
        .iter()
        .find(|provider| provider.name == name)
}

pub(super) fn available_providers() -> String {
    BUILTIN_PROVIDERS
        .iter()
        .filter(|provider| !provider.authorize_url.is_empty())
        .map(|provider| provider.name)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn suggest_provider(name: &str) -> Option<&'static str> {
    BUILTIN_PROVIDERS
        .iter()
        .map(|provider| provider.name)
        .min_by_key(|provider| levenshtein_distance(name, provider))
        .filter(|provider| levenshtein_distance(name, provider) <= 2)
}

fn levenshtein_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut dp = vec![vec![0; b.len() + 1]; a.len() + 1];

    for (i, item) in dp.iter_mut().enumerate().take(a.len() + 1) {
        item[0] = i;
    }
    for (j, item) in dp[0].iter_mut().enumerate().take(b.len() + 1) {
        *item = j;
    }

    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }

    dp[a.len()][b.len()]
}

pub(super) fn is_safe_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.')
}

pub(super) fn validate_provider_name(name: &str) -> std::result::Result<(), String> {
    if is_safe_provider_name(name) {
        Ok(())
    } else {
        Err(
            "provider name must use only ASCII letters, numbers, periods, underscores, or hyphens"
                .to_string(),
        )
    }
}

pub(super) fn flag(map: &HashMap<String, Value>, key: &str, default: bool) -> Result<bool> {
    match setting(map, key)? {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(IntentError::type_error(format!(
            "Provider {key} must be a Bool"
        ))),
    }
}

pub(super) fn scopes(map: &HashMap<String, Value>) -> Result<Option<Vec<String>>> {
    match setting(map, "scopes")? {
        None => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match unpack(item) {
                Ok(Some(Value::String(s))) => Ok(s.clone()),
                _ => Err(IntentError::type_error(
                    "Provider scopes must contain only strings",
                )),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(_) => Err(IntentError::type_error(
            "Provider scopes must be an array of strings",
        )),
    }
}

/// Only public parameters belong in an authorization URL. Never forward a
/// credential or a second copy of a parameter owned by the OAuth flow.
pub(super) fn public_params(
    fields: &HashMap<String, Value>,
    builtin_options: bool,
) -> Result<HashMap<String, String>> {
    let mut params = HashMap::new();
    for (key, value) in fields {
        if builtin_options && matches!(key.as_str(), "use_pkce" | "scopes") {
            continue;
        }
        let text = match unpack(value) {
            Ok(None) => continue,
            Ok(Some(Value::String(s))) => s,
            _ => {
                return Err(IntentError::type_error(
                    "Provider extra_params must contain only strings",
                ))
            }
        };
        // Built-in providers historically forward arbitrary plain strings. Don't
        // start exposing an unrelated wrapped setting as a new URL parameter.
        if builtin_options
            && !matches!(value, Value::String(_))
            && !matches!(key.as_str(), "prompt" | "access_type")
        {
            return Err(IntentError::type_error(
                "Provider extra_params: pass a plain string for a public extension parameter",
            ));
        }
        if matches!(
            key.to_ascii_lowercase().as_str(),
            "client_secret"
                | "client_assertion"
                | "password"
                | "code"
                | "access_token"
                | "refresh_token"
                | "id_token"
                | "client_id"
                | "state"
                | "nonce"
                | "response_type"
                | "redirect_uri"
                | "scope"
                | "code_verifier"
                | "code_challenge"
                | "code_challenge_method"
        ) {
            return Err(IntentError::type_error(
                "Provider extra_params cannot include credentials or reserved OAuth fields",
            ));
        }
        params.insert(key.clone(), text.clone());
    }
    Ok(params)
}

pub(super) enum Source<'a> {
    Server,
    Standalone,
    Custom(&'a str),
}

/// The three entry points share field validation but keep their own defaults.
pub(super) fn value_map_to_provider(
    map: &HashMap<String, Value>,
    source: Source,
) -> Result<ProviderConfig> {
    let required = |key: &str| {
        text_setting(map, key)?
            .ok_or_else(|| IntentError::type_error(format!("Provider must have '{key}'")))
    };
    let custom = matches!(source, Source::Custom(_));
    let name = match source {
        Source::Custom(name) => name.to_owned(),
        _ => required("name")?,
    };
    validate_provider_name(&name).map_err(IntentError::type_error)?;
    let authorize_url = required("authorize_url")?;
    let token_url = required("token_url")?;
    let client_id = required("client_id")?;
    let client_secret = match source {
        Source::Standalone => required("client_secret")?,
        _ => text_setting(map, "client_secret")?.unwrap_or_default(),
    };
    let issuer = text_setting(map, "issuer")?;
    let extra_params = match setting(map, "extra_params")? {
        None => HashMap::new(),
        Some(Value::Map(params)) => public_params(params, false)?,
        Some(_) => {
            return Err(IntentError::type_error(
                "Provider extra_params must be a map",
            ))
        }
    };
    Ok(ProviderConfig {
        name,
        client_id,
        client_secret,
        authorize_url,
        token_url,
        userinfo_url: text_setting(map, "userinfo_url")?.unwrap_or_default(),
        scopes: scopes(map)?.unwrap_or_else(|| {
            if custom {
                vec!["openid".into(), "email".into(), "profile".into()]
            } else {
                Vec::new()
            }
        }),
        supports_oidc: flag(map, "supports_oidc", custom && issuer.is_some())?,
        issuer,
        jwks_uri: text_setting(map, "jwks_uri")?,
        use_pkce: flag(map, "use_pkce", false)?,
        extra_params,
    })
}

pub fn provider_to_value(provider: &ProviderConfig) -> Value {
    let mut map = HashMap::new();
    map.insert("_provider".to_string(), Value::Bool(true));
    map.insert("name".to_string(), Value::String(provider.name.clone()));
    map.insert(
        "client_id".to_string(),
        Value::String(provider.client_id.clone()),
    );
    map.insert(
        "client_secret".to_string(),
        Value::String(provider.client_secret.clone()),
    );
    map.insert(
        "authorize_url".to_string(),
        Value::String(provider.authorize_url.clone()),
    );
    map.insert(
        "token_url".to_string(),
        Value::String(provider.token_url.clone()),
    );
    map.insert(
        "userinfo_url".to_string(),
        Value::String(provider.userinfo_url.clone()),
    );
    map.insert(
        "scopes".to_string(),
        Value::Array(
            provider
                .scopes
                .iter()
                .map(|scope| Value::String(scope.clone()))
                .collect(),
        ),
    );
    map.insert("use_pkce".to_string(), Value::Bool(provider.use_pkce));
    map.insert(
        "supports_oidc".to_string(),
        Value::Bool(provider.supports_oidc),
    );

    if let Some(issuer) = &provider.issuer {
        map.insert("issuer".to_string(), Value::String(issuer.clone()));
    }
    if let Some(uri) = &provider.jwks_uri {
        map.insert("jwks_uri".into(), Value::String(uri.clone()));
    }
    if !provider.extra_params.is_empty() {
        let mut extra = HashMap::new();
        for (key, value) in &provider.extra_params {
            extra.insert(key.clone(), Value::String(value.clone()));
        }
        map.insert("extra_params".to_string(), Value::Map(extra));
    }

    Value::Map(map)
}

pub fn value_to_provider(value: &Value) -> Result<ProviderConfig> {
    let Value::Map(map) = value else {
        return Err(IntentError::type_error("Provider must be a map"));
    };
    value_map_to_provider(map, Source::Standalone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Value {
        Value::String(s.to_owned())
    }

    fn provider() -> HashMap<String, Value> {
        HashMap::from([
            ("name".into(), text("fixture")),
            ("client_id".into(), text("id")),
            ("client_secret".into(), text("test")),
            ("authorize_url".into(), text("https://idp.invalid/a")),
            ("token_url".into(), text("https://idp.invalid/t")),
        ])
    }

    #[test]
    fn server_and_standalone_provider_fields_agree() {
        let mut fields = provider();
        fields.extend([
            ("use_pkce".into(), Value::some(Value::Bool(true))),
            ("supports_oidc".into(), Value::ok(Value::Bool(true))),
            (
                "scopes".into(),
                Value::some(Value::array(vec![Value::ok(text("email"))])),
            ),
            ("issuer".into(), Value::some(text("https://idp.invalid"))),
            (
                "userinfo_url".into(),
                Value::ok(text("https://idp.invalid/info")),
            ),
            (
                "jwks_uri".into(),
                Value::some(text("https://idp.invalid/keys")),
            ),
            (
                "extra_params".into(),
                Value::ok(Value::Map(HashMap::from([(
                    "prompt".into(),
                    Value::some(text("consent")),
                )]))),
            ),
        ]);
        let map = Value::Map(fields);
        let config =
            super::super::parse_enable_auth_args(&[Value::array(vec![map.clone()])]).unwrap();
        let direct = value_to_provider(&map).unwrap();
        let roundtrip = value_to_provider(&provider_to_value(&direct)).unwrap();
        for p in [&config.providers[0], &direct, &roundtrip] {
            assert!(p.use_pkce && p.supports_oidc);
            assert_eq!(p.scopes, ["email"]);
            assert_eq!(p.issuer.as_deref(), Some("https://idp.invalid"));
            assert_eq!(p.userinfo_url, "https://idp.invalid/info");
            assert_eq!(p.jwks_uri.as_deref(), Some("https://idp.invalid/keys"));
            assert_eq!(p.extra_params["prompt"], "consent");
        }
    }

    #[test]
    fn bad_settings_are_rejected_without_echoing_the_payload() {
        for (field, value) in [
            ("use_pkce", Value::some(Value::err(text("private detail")))),
            ("supports_oidc", text("false")),
            ("client_secret", Value::err(text("private detail"))),
            ("scopes", Value::array(vec![text("email"), Value::none()])),
            (
                "extra_params",
                Value::Map(HashMap::from([(
                    "prompt".into(),
                    Value::err(text("private detail")),
                )])),
            ),
            (
                "extra_params",
                Value::Map(HashMap::from([(
                    "client_secret".into(),
                    Value::some(text("private detail")),
                )])),
            ),
        ] {
            let mut fields = provider();
            fields.insert(field.into(), value);
            let map = Value::Map(fields);
            let server = super::super::parse_auth_provider(1, &map)
                .unwrap_err()
                .to_string();
            let direct = value_to_provider(&map).unwrap_err().to_string();
            for error in [server, direct] {
                assert!(error.contains(field) && !error.contains("private detail"));
            }
        }
    }
}
