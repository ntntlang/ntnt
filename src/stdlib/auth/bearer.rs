//! Offline verification of issuer-signed JWT access tokens. All trust inputs
//! come from the application's configuration, never from the JWT header.
use super::{json_to_value_map, make_err, make_ok, IntentError, Result, Value};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use std::collections::HashMap;

pub(super) fn oauth_validate(args: &[Value]) -> Result<Value> {
    let [Value::String(token), Value::Map(options)] = args else {
        return Err(IntentError::type_error(
            "oauth_validate expects a token string and an options map".to_owned(),
        ));
    };
    match verify(token, options) {
        Ok(claims) => Ok(make_ok(Value::Map(claims))),
        Err(message) => Ok(make_err(Value::String(message.to_owned()))),
    }
}

fn verify(
    token: &str,
    options: &HashMap<String, Value>,
) -> std::result::Result<HashMap<String, Value>, &'static str> {
    const CONFIG: &str = "oauth_validate requires issuer, audience, public_key (trusted PEM), and algorithm from application configuration";
    const INVALID: &str = "Invalid OAuth access token";
    if options.keys().any(|k| {
        !matches!(
            k.as_str(),
            "issuer" | "audience" | "public_key" | "algorithm"
        )
    }) {
        return Err(CONFIG);
    }
    let option = |name: &str| match options.get(name) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.as_str()),
        _ => Err(CONFIG),
    };
    let issuer = option("issuer")?;
    let audience = option("audience")?;
    let pem = option("public_key")?.as_bytes();
    let algorithm: Algorithm = option("algorithm")?
        .parse()
        .map_err(|_| "Unsupported OAuth access-token signature algorithm")?;
    let key = match algorithm {
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => DecodingKey::from_rsa_pem(pem),
        Algorithm::ES256 | Algorithm::ES384 => DecodingKey::from_ec_pem(pem),
        Algorithm::EdDSA => DecodingKey::from_ed_pem(pem),
        _ => return Err("Unsupported OAuth access-token signature algorithm"),
    }
    .map_err(|_| "Invalid OAuth issuer public_key for the configured algorithm")?;

    let mut policy = Validation::new(algorithm);
    policy.set_issuer(&[issuer]);
    policy.set_audience(&[audience]);
    policy.set_required_spec_claims(&["exp", "iss", "aud"]);
    policy.validate_nbf = true;
    policy.leeway = 0;
    // jsonwebtoken accepts equality with its cutoff; exp is exclusive.
    policy.reject_tokens_expiring_in_less_than = 1;
    let token = match token.split_once(' ') {
        Some((scheme, value)) if scheme.eq_ignore_ascii_case("Bearer") => {
            value.trim_start_matches(' ')
        }
        _ => token,
    };
    let verified = decode::<serde_json::Value>(token, &key, &policy).map_err(|_| INVALID)?;
    // ID tokens are not API access tokens, even when issuer, audience, and key coincide.
    let typ = verified.header.typ.as_deref().unwrap_or_default();
    if !(typ.eq_ignore_ascii_case("at+jwt") || typ.eq_ignore_ascii_case("application/at+jwt"))
        || verified.header.crit.is_some()
        || verified.claims["iss"].as_str() != Some(issuer)
        || verified.claims.get("nbf").is_some_and(|v| !v.is_number())
    {
        return Err(INVALID);
    }
    json_to_value_map(&verified.claims).map_err(|_| INVALID)
}
