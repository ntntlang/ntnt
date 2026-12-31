//! Email Sending Module (std/email)
//!
//! SMTP email via the `lettre` crate (DD-058 item 2): signup confirmations,
//! password resets, notifications, contact forms. Configure once at startup
//! with `configure_email()`, then `send_email()` returns
//! `Ok(map { "message_id": ... })` or `Err(message)`.
//!
//! For development and CI there is a log transport
//! (`"transport": "log"` in the config, or `NTNT_EMAIL_MODE=log`): emails
//! are printed to stderr and reported as sent, so app code and tests run
//! without an SMTP server.

use super::data::{setting, text_setting, unpack};
use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use lettre::message::{header::ContentType, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use std::collections::HashMap;
use std::sync::Mutex;

/// SMTP configuration set by configure_email()
#[derive(Debug, Clone)]
struct EmailConfig {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
    from: String,
    from_name: Option<String>,
    /// "starttls" | "implicit" | "none" (defaulted from the port)
    tls: String,
    /// "smtp" | "log"
    transport: String,
}

/// Global config + cached pooled transport (rebuilt on configure_email).
/// Process-wide like std/log's level; the pool makes send_email_batch and
/// hot request paths reuse connections.
#[allow(clippy::type_complexity)]
static EMAIL_STATE: Mutex<Option<(EmailConfig, Option<SmtpTransport>)>> = Mutex::new(None);

fn get_string(map: &HashMap<String, Value>, key: &str) -> Result<Option<String>> {
    let text = text_setting(map, key)?;
    if matches!(key, "from" | "reply_to") && text.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err(IntentError::type_error(format!(
            "Invalid email address in {key}"
        )));
    }
    Ok(text.filter(|s| !s.is_empty()))
}

/// Check the effective mode both when installing a config and at checkout:
/// the environment override can change before a send.
fn transport_mode(config: &EmailConfig) -> Result<String> {
    let mode = std::env::var("NTNT_EMAIL_MODE")
        .ok()
        .filter(|m| m == "log" || m == "smtp")
        .unwrap_or_else(|| config.transport.clone());
    if mode == "smtp" && config.host.trim().is_empty() {
        return Err(IntentError::type_error(
            "configure_email() requires a host for SMTP",
        ));
    }
    Ok(mode)
}

fn parse_config(map: &HashMap<String, Value>) -> Result<EmailConfig> {
    let transport = text_setting(map, "transport")?.unwrap_or_else(|| "smtp".to_string());
    if transport != "smtp" && transport != "log" {
        return Err(IntentError::type_error(
            "configure_email(): transport must be smtp or log",
        ));
    }
    let from = get_string(map, "from")?
        .ok_or_else(|| IntentError::type_error("configure_email() requires a \"from\" address"))?;
    let host = get_string(map, "host")?.unwrap_or_default();
    if transport == "smtp" && host.trim().is_empty() {
        return Err(IntentError::type_error(
            "configure_email() requires a host for SMTP",
        ));
    }
    let port = match setting(map, "port")? {
        None => Some(587),
        Some(Value::Int(p)) => u16::try_from(*p).ok(),
        Some(Value::String(s)) => s.parse::<u16>().ok(),
        _ => None,
    }
    .filter(|p| *p != 0)
    .ok_or_else(|| {
        IntentError::type_error("configure_email(): port invalid or out of range (1-65535)")
    })?;
    let tls = match text_setting(map, "tls")? {
        Some(mode) if ["starttls", "implicit", "none"].contains(&mode.as_str()) => mode,
        Some(_) => {
            return Err(IntentError::type_error(
                "configure_email(): tls must be starttls, implicit or none",
            ))
        }
        None if port == 465 => "implicit".to_string(),
        None => "starttls".to_string(),
    };
    let config = EmailConfig {
        host,
        port,
        username: get_string(map, "username")?,
        password: get_string(map, "password")?,
        from,
        from_name: get_string(map, "from_name")?,
        tls,
        transport,
    };
    if config.username.is_some() != config.password.is_some() {
        return Err(IntentError::type_error(
            "configure_email() requires both username and password or neither",
        ));
    }
    // Validate the default sender before replacing a working configuration.
    parse_mailbox(&config.from, config.from_name.as_deref(), "from")?;
    Ok(config)
}

fn build_transport(config: &EmailConfig) -> Result<SmtpTransport> {
    let mut builder = SmtpTransport::builder_dangerous(&config.host).port(config.port);
    if config.tls != "none" {
        use lettre::transport::smtp::client::{Certificate, CertificateStore, Tls, TlsParameters};
        let trust = crate::stdlib::tls_trust::host_trust().map_err(IntentError::runtime_error)?;
        // Do not let lettre select a separate trust source or a bundled fallback.
        let mut parameters =
            TlsParameters::builder(config.host.clone()).certificate_store(CertificateStore::None);
        for certificate in &trust.certificates {
            let certificate =
                Certificate::from_der(certificate.as_ref().to_vec()).map_err(|e| {
                    IntentError::runtime_error(format!("Email host CA setup failed: {}", e))
                })?;
            parameters = parameters.add_root_certificate(certificate);
        }
        let parameters = parameters
            .build_rustls()
            .map_err(|e| IntentError::runtime_error(format!("Email TLS setup failed: {}", e)))?;
        builder = builder.tls(if config.tls == "implicit" {
            Tls::Wrapper(parameters)
        } else {
            Tls::Required(parameters)
        });
    }
    if let (Some(user), Some(pass)) = (&config.username, &config.password) {
        builder = builder.credentials(Credentials::new(user.clone(), pass.clone()));
    }
    Ok(builder.build())
}

/// Parse a mailbox as "Name <addr>" or bare "addr"
fn parse_mailbox(addr: &str, name: Option<&str>, field: &str) -> Result<Mailbox> {
    let rendered = match name {
        Some(n) => format!("{} <{}>", n, addr),
        None => addr.to_string(),
    };
    // Do not include addresses (especially blind copies) in diagnostics.
    rendered
        .parse()
        .map_err(|_| IntentError::type_error(format!("Invalid email address in {field}")))
}

fn parse_address_list(value: &Value, field: &str) -> Result<Vec<Mailbox>> {
    match value {
        Value::String(s) => Ok(vec![parse_mailbox(s, None, field)?]),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let path = format!("{field}[{i}]");
                match unpack(item) {
                    Ok(Some(Value::String(s))) => parse_mailbox(s, None, &path),
                    _ => Err(IntentError::type_error(format!(
                        "send_email(): {path} must be a string"
                    ))),
                }
            })
            .collect(),
        _ => Err(IntentError::type_error(format!(
            "send_email(): {field} must be a string or array of strings"
        ))),
    }
}

/// Build a lettre Message from send_email() options, returning the message
/// and its generated message id
fn build_message(config: &EmailConfig, opts: &HashMap<String, Value>) -> Result<(Message, String)> {
    let to_value = setting(opts, "to")?.ok_or_else(|| {
        IntentError::type_error("send_email() requires a \"to\" address".to_string())
    })?;
    let to_boxes = parse_address_list(to_value, "to")?;
    if to_boxes.is_empty() {
        return Err(IntentError::type_error(
            "send_email(): \"to\" must contain at least one address".to_string(),
        ));
    }

    let subject = get_string(opts, "subject")?.ok_or_else(|| {
        IntentError::type_error("send_email() requires a \"subject\"".to_string())
    })?;

    let text = get_string(opts, "text")?;
    let html = get_string(opts, "html")?;
    if text.is_none() && html.is_none() {
        return Err(IntentError::type_error(
            "send_email() requires \"text\" and/or \"html\" content".to_string(),
        ));
    }

    // Per-message from override falls back to the configured sender
    let from_addr = get_string(opts, "from")?.unwrap_or_else(|| config.from.clone());
    let from_name = get_string(opts, "from_name")?.or_else(|| config.from_name.clone());
    let from_box = parse_mailbox(&from_addr, from_name.as_deref(), "from")?;

    let message_id = format!(
        "<{}@{}>",
        uuid::Uuid::new_v4(),
        config
            .host
            .split(':')
            .next()
            .filter(|h| !h.is_empty())
            .unwrap_or("ntnt.local")
    );

    let mut builder = Message::builder()
        .from(from_box)
        .subject(&subject)
        .message_id(Some(message_id.clone()));

    for mailbox in to_boxes {
        builder = builder.to(mailbox);
    }
    if let Some(cc) = setting(opts, "cc")? {
        for mailbox in parse_address_list(cc, "cc")? {
            builder = builder.cc(mailbox);
        }
    }
    if let Some(bcc) = setting(opts, "bcc")? {
        for mailbox in parse_address_list(bcc, "bcc")? {
            builder = builder.bcc(mailbox);
        }
    }
    if let Some(reply_to) = get_string(opts, "reply_to")? {
        builder = builder.reply_to(parse_mailbox(&reply_to, None, "reply_to")?);
    }

    let message = match (text, html) {
        (Some(text), Some(html)) => {
            builder.multipart(MultiPart::alternative_plain_html(text, html))
        }
        (Some(text), None) => builder.singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .body(text),
        ),
        (None, Some(html)) => builder.singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_HTML)
                .body(html),
        ),
        (None, None) => unreachable!("checked above"),
    }
    .map_err(|e| IntentError::type_error(format!("send_email(): invalid message: {}", e)))?;

    Ok((message, message_id))
}

/// Render a sent-result map: map { "message_id": ..., "transport": ... }
fn sent_result(message_id: String, transport: &str) -> Value {
    let mut result = HashMap::new();
    result.insert("message_id".to_string(), Value::String(message_id));
    result.insert(
        "transport".to_string(),
        Value::String(transport.to_string()),
    );
    Value::ok(Value::Map(result))
}

fn log_email(message: &Message, message_id: &str) {
    // Use the validated headers, not the original wrappers or the SMTP
    // envelope (which also contains blind-copy recipients).
    let to = message.headers().get_raw("To").unwrap_or_default();
    let subject = message.headers().get_raw("Subject").unwrap_or_default();
    eprintln!(
        "[EMAIL:log] to: {} | subject: {} | id: {}",
        to.escape_debug(),
        subject.escape_debug(),
        message_id.escape_debug()
    );
}

/// Check out the config and (for smtp mode) the shared pooled transport.
/// The global lock is held only for this lookup — never across network
/// I/O — so concurrent senders (spawned tasks, job workers) don't
/// serialize behind one SMTP round-trip. SmtpTransport clones share the
/// underlying connection pool.
fn with_transport(
    send: impl FnOnce(&EmailConfig, Option<&SmtpTransport>) -> Result<Value>,
) -> Result<Value> {
    let mut guard = EMAIL_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((config, transport_slot)) = guard.as_mut() else {
        return Err(IntentError::runtime_error(
            "configure_email() has not been called — configure SMTP (or \"transport\": \"log\") at startup"
                .to_string(),
        ));
    };
    // A missing configure_email call is a programming error. After setup,
    // transport failures belong to the caller's single or batch Result.
    let transport = match checkout(config, transport_slot) {
        Ok(transport) => transport,
        Err(e) => return Ok(Value::err(Value::String(e.to_string()))),
    };
    let config = config.clone();
    drop(guard);
    send(&config, transport.as_ref())
}

fn checkout(
    config: &EmailConfig,
    slot: &mut Option<SmtpTransport>,
) -> Result<Option<SmtpTransport>> {
    if transport_mode(config)? != "smtp" {
        return Ok(None);
    }
    if slot.is_none() {
        *slot = Some(build_transport(config)?);
    }
    Ok(slot.clone())
}

/// Send one email through the checked-out transport (None = log mode).
/// Runs entirely outside the global lock.
fn dispatch(
    config: &EmailConfig,
    transport: Option<&SmtpTransport>,
    opts: &HashMap<String, Value>,
) -> Result<Value> {
    let (message, message_id) = match build_message(config, opts) {
        Ok(built) => built,
        // Bad options are a per-email Err value, not a hard error, so
        // batch sends can report per-item failures
        Err(e) => return Ok(Value::err(Value::String(e.to_string()))),
    };

    let Some(transport) = transport else {
        log_email(&message, &message_id);
        return Ok(sent_result(message_id, "log"));
    };

    match transport.send(&message) {
        Ok(_) => Ok(sent_result(message_id, "smtp")),
        Err(e) => Ok(Value::err(Value::String(format!(
            "Failed to send email: {}",
            e
        )))),
    }
}

fn require_config_map(value: &Value, function: &str) -> Result<HashMap<String, Value>> {
    match value {
        Value::Map(m) => Ok(m.clone()),
        other => Err(IntentError::type_error(format!(
            "{}() requires a map, got {}",
            function,
            other.type_name()
        ))),
    }
}

/// Initialize the std/email module
pub fn init() -> HashMap<String, Value> {
    let mut module: HashMap<String, Value> = HashMap::new();

    // @ntnt configure_email
    // @module std/email
    // @module_description SMTP email sending with a log transport for development
    // @signature configure_email(config: Map<String, Any>) -> Unit
    // Configure the SMTP transport. Call once at startup, before send_email().
    //
    // Config keys: "host" (required for smtp), "port" (default 587), "username",
    // "password", "from" (required), "from_name", "tls" ("starttls" | "implicit" |
    // "none"; defaults from the port — 465 is implicit, others STARTTLS), and
    // "transport" ("smtp" | "log"). The log transport prints emails to stderr and
    // reports them as sent — use it in development and tests. The NTNT_EMAIL_MODE
    // env var ("log" or "smtp") overrides the configured transport.
    // Map fields accept Some(x) and Ok(x); None omits a field. An Err or a wrong
    // type rejects configuration. Supply both username and password or neither.
    // SMTP TLS uses host CA roots (or SSL_CERT_FILE / SSL_CERT_DIR), never bundled
    // roots. No usable host roots is a transport setup error before TCP contact.
    // Trust is cached at first TLS use; restart NTNT after updating host trust.
    // Log transport and explicit tls:"none" do not require a CA store.
    // @param config SMTP configuration map.
    // @returns Unit
    // @see_also send_email, send_email_batch, get_env
    // @since v0.4.12
    // @tags #email, #smtp
    // @error TypeError ~ "requires a \"from\" address" fix: "Add \"from\": \"hello@myapp.com\" to the config"
    // @example configure_email(map { "host": "smtp.example.com", "from": "hello@myapp.com", "username": "u", "password": "p" }) ~ "Production SMTP"
    // @example configure_email(map { "transport": "log", "from": "dev@localhost" }) ~ "Development: log emails instead of sending"
    module.insert(
        "configure_email".to_string(),
        Value::NativeFunction {
            name: "configure_email".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let config = super::data::with_private_settings(|| {
                    let map = require_config_map(&args[0], "configure_email")?;
                    let config = parse_config(&map)?;
                    transport_mode(&config)?;
                    Ok(config)
                })?;
                let mut guard = EMAIL_STATE.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some((config, None));
                Ok(Value::Unit)
            },
        },
    );

    // @ntnt send_email
    // @module std/email
    // @signature send_email(opts: Map<String, Any>) -> Result<Map<String, String>, String>
    // Send a single email through the configured transport.
    //
    // Options: "to" (string or array, required), "subject" (required), "text"
    // and/or "html" (at least one required — both sends a multipart message with
    // a plain-text fallback), "cc", "bcc", "reply_to", and per-message "from" /
    // "from_name" overrides. Returns Ok(map { "message_id", "transport" }) or
    // Err(message). Invalid options and SMTP failures are Err values (use
    // `otherwise` or match), not runtime errors.
    // Fields and recipient entries accept Some(x) and Ok(x). None omits an optional
    // field, not a list entry. An Err or invalid override fails only this message.
    // @param opts The email to send.
    // @returns Ok with the generated message id, or Err with the failure reason.
    // @see_also configure_email, send_email_batch, template
    // @since v0.4.12
    // @tags #email, #smtp
    // @error RuntimeError ~ "configure_email() has not been called" fix: "Call configure_email() at startup before sending"
    // @example send_email(map { "to": "user@example.com", "subject": "Welcome!", "text": "Hello!" }) ~ "Plain text email"
    // @example send_email(map { "to": "user@example.com", "subject": "Welcome!", "html": template("emails/welcome.html", map { "name": name }), "text": "Welcome!" }) ~ "HTML with text fallback"
    // @gotcha Returns Err for bad addresses or SMTP failures instead of crashing — always handle the Result.
    module.insert(
        "send_email".to_string(),
        Value::NativeFunction {
            name: "send_email".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let opts = require_config_map(&args[0], "send_email")?;
                with_transport(|config, transport| dispatch(config, transport, &opts))
            },
        },
    );

    // @ntnt send_email_batch
    // @module std/email
    // @signature send_email_batch(emails: Array<Map<String, Any>>) -> Result<Array<Any>, String>
    // Send multiple emails, reusing one SMTP connection.
    //
    // Each entry takes the same options as send_email(). Returns Ok with an
    // array of per-email results (each Ok(map) or Err(message), in input
    // order); a hard Err is returned only when the transport itself cannot be
    // set up. One bad email does not stop the rest.
    // @param emails Array of email option maps.
    // @returns Ok(array of per-email results), or Err for transport setup failure.
    // @see_also send_email, configure_email
    // @since v0.4.12
    // @tags #email, #smtp
    // @example send_email_batch([map { "to": "a@x.co", "subject": "Hi", "text": "..." }, map { "to": "b@x.co", "subject": "Hi", "text": "..." }]) ~ "Two emails, one connection"
    module.insert(
        "send_email_batch".to_string(),
        Value::NativeFunction {
            name: "send_email_batch".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let emails = match &args[0] {
                    Value::Array(items) => items.clone(),
                    other => {
                        return Err(IntentError::type_error(format!(
                            "send_email_batch() requires an array of email maps, got {}",
                            other.type_name()
                        )))
                    }
                };
                with_transport(|config, transport| {
                    let mut results = Vec::with_capacity(emails.len());
                    for email in &emails {
                        // A non-map entry is also a per-message failure.
                        let result = match require_config_map(email, "send_email_batch") {
                            Ok(opts) => dispatch(config, transport, &opts)?,
                            Err(e) => Value::err(Value::String(e.to_string())),
                        };
                        results.push(result);
                    }
                    Ok(Value::ok(Value::array(results)))
                })
            },
        },
    );

    module
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: Vec<(&str, Value)>) -> HashMap<String, Value> {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    fn log_config() -> EmailConfig {
        parse_config(&map(vec![
            ("transport", s("log")),
            ("from", s("dev@localhost")),
        ]))
        .unwrap()
    }

    #[test]
    fn wrapped_settings_reach_the_config_and_failures_are_not_defaults() {
        let mut fields = map(vec![
            ("transport", Value::some(Value::ok(s("log")))),
            ("from", s("dev@example.com")),
            ("host", Value::ok(s("mail.example.com"))),
            ("username", Value::some(s("name"))),
            ("password", Value::ok(s("fixture"))),
            ("from_name", Value::none()),
            ("port", Value::some(Value::Int(465))),
            ("tls", Value::ok(s("starttls"))),
        ]);
        let parsed = parse_config(&fields).unwrap();
        assert_eq!(parsed.transport, "log");
        assert_eq!(parsed.host, "mail.example.com");
        assert_eq!(parsed.username.as_deref(), Some("name"));
        assert_eq!(parsed.password.as_deref(), Some("fixture"));
        assert_eq!(parsed.from_name, None);
        assert_eq!(parsed.port, 465);
        assert_eq!(parsed.tls, "starttls");
        fields.insert("port".into(), Value::none());
        assert_eq!(parse_config(&fields).unwrap().port, 587);
        for key in [
            "username",
            "password",
            "transport",
            "tls",
            "from_name",
            "host",
            "port",
        ] {
            let mut invalid = fields.clone();
            invalid.insert(key.into(), Value::some(Value::err(s("private detail"))));
            let error = parse_config(&invalid).unwrap_err().to_string();
            assert!(
                error.contains(key) && error.contains("Err") && !error.contains("private detail"),
                "{error}"
            );
        }
    }

    #[test]
    fn wrapped_message_fields_are_present_in_the_built_message() {
        let fields = map(vec![
            (
                "to",
                Value::ok(Value::array(vec![Value::some(s("a@example.com"))])),
            ),
            ("cc", Value::none()),
            ("bcc", Value::some(s("hidden@example.com"))),
            ("reply_to", Value::some(s("reply@example.com"))),
            ("from", Value::ok(s("other@example.com"))),
            ("from_name", Value::ok(s("Team"))),
            ("subject", Value::some(s("Hello"))),
            ("text", Value::ok(s("plain"))),
            ("html", Value::ok(s("<b>rich</b>"))),
        ]);
        let (message, _) = build_message(&log_config(), &fields).unwrap();
        let rendered = String::from_utf8(message.formatted()).unwrap();
        for part in [
            "To: a@example.com",
            "Reply-To: reply@example.com",
            "Team <other@example.com>",
            "Subject: Hello",
            "multipart/alternative",
            "<b>rich</b>",
        ] {
            assert!(rendered.contains(part), "{part} missing: {rendered}");
        }
        assert!(!rendered.contains("hidden@example.com"));
        assert!(message
            .envelope()
            .to()
            .iter()
            .any(|a| a.to_string() == "hidden@example.com"));
    }

    #[test]
    fn wrapped_port_strings_obey_the_same_range_as_integers() {
        let config = |port| {
            parse_config(&map(vec![
                ("host", s("mail.example.com")),
                ("from", s("a@example.com")),
                ("port", port),
            ]))
        };
        for invalid in [
            Value::some(s("0")),
            Value::ok(s("00")),
            Value::some(s("65536")),
        ] {
            assert!(config(invalid).unwrap_err().to_string().contains("port"));
        }
        assert_eq!(config(Value::some(s("1"))).unwrap().port, 1);
        assert_eq!(config(Value::ok(s("65535"))).unwrap().port, 65535);
    }

    #[test]
    fn config_requires_from() {
        let err = parse_config(&map(vec![("host", s("smtp.example.com"))])).unwrap_err();
        assert!(err.to_string().contains("from"));
    }

    #[test]
    fn config_requires_host_for_smtp_but_not_log() {
        let err = parse_config(&map(vec![("from", s("a@b.co"))])).unwrap_err();
        assert!(err.to_string().contains("host"));
        assert!(parse_config(&map(vec![("transport", s("log")), ("from", s("a@b.co"))])).is_ok());
    }

    #[test]
    fn out_of_range_port_gets_clear_message() {
        let err = parse_config(&map(vec![
            ("host", s("smtp.example.com")),
            ("from", s("a@b.co")),
            ("port", Value::Int(70000)),
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("out of range"), "got: {}", err);
    }

    #[test]
    fn tls_defaults_from_port() {
        let implicit = parse_config(&map(vec![
            ("host", s("smtp.example.com")),
            ("port", Value::Int(465)),
            ("from", s("a@b.co")),
        ]))
        .unwrap();
        assert_eq!(implicit.tls, "implicit");

        let starttls = parse_config(&map(vec![
            ("host", s("smtp.example.com")),
            ("from", s("a@b.co")),
        ]))
        .unwrap();
        assert_eq!(starttls.tls, "starttls");
        assert_eq!(starttls.port, 587);
    }

    #[test]
    fn message_requires_to_subject_and_content() {
        let config = log_config();
        let missing_to = build_message(&config, &map(vec![("subject", s("Hi"))])).unwrap_err();
        assert!(missing_to.to_string().contains("to"));

        let missing_subject = build_message(&config, &map(vec![("to", s("a@b.co"))])).unwrap_err();
        assert!(missing_subject.to_string().contains("subject"));

        let missing_body = build_message(
            &config,
            &map(vec![("to", s("a@b.co")), ("subject", s("Hi"))]),
        )
        .unwrap_err();
        assert!(missing_body.to_string().contains("text"));
    }

    #[test]
    fn message_builds_with_multiple_recipients_and_html() {
        let config = log_config();
        let (message, id) = build_message(
            &config,
            &map(vec![
                ("to", Value::array(vec![s("a@b.co"), s("c@d.co")])),
                ("cc", s("cc@b.co")),
                ("reply_to", s("reply@b.co")),
                ("subject", s("Hello")),
                ("text", s("plain")),
                ("html", s("<b>rich</b>")),
            ]),
        )
        .unwrap();
        assert!(id.starts_with('<') && id.ends_with('>'));
        let rendered = String::from_utf8(message.formatted()).unwrap();
        assert!(rendered.contains("a@b.co"));
        assert!(rendered.contains("multipart/alternative"));
    }

    #[test]
    fn invalid_address_is_rejected() {
        let config = log_config();
        let err = build_message(
            &config,
            &map(vec![
                ("to", s("not an address")),
                ("subject", s("Hi")),
                ("text", s("x")),
            ]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Invalid email address"));
    }

    #[test]
    fn per_message_from_overrides_config() {
        let config = log_config();
        let (message, _) = build_message(
            &config,
            &map(vec![
                ("to", s("a@b.co")),
                ("from", s("other@sender.co")),
                ("from_name", s("Other")),
                ("subject", s("Hi")),
                ("text", s("x")),
            ]),
        )
        .unwrap();
        let rendered = String::from_utf8(message.formatted()).unwrap();
        assert!(rendered.contains("other@sender.co"));
        assert!(rendered.contains("Other"));
    }
}
