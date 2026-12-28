use super::{Capture, Failure, Field, Method, Outcome, Plan, Report, Step, StepResult};
use reqwest::{blocking::Client, redirect::Policy, Url};
use std::{
    collections::HashMap,
    io::Read,
    net::SocketAddr,
    time::{Duration, Instant},
};

const BODY_LIMIT: usize = 1024 * 1024;
const VALUE_LIMIT: usize = 4096;
type Values = HashMap<String, String>;

pub(super) fn run(plan: &Plan, addr: SocketAddr) -> Report {
    let mut report = Report::pending(plan);
    let mut clients = HashMap::new();
    let mut values = Values::new();
    for (step, result) in plan.steps.iter().zip(&mut report.steps) {
        let outcome = request(addr, step, &mut clients, &mut values, result);
        if let Err(failure) = outcome {
            result.outcome = Outcome::Fail;
            result.failure = Some(failure);
            break;
        }
        result.outcome = Outcome::Pass;
    }
    report
}

fn destination(addr: SocketAddr, path: &str, values: &Values) -> Result<Url, Failure> {
    let mut url = Url::parse(&format!("http://{addr}/")).map_err(|_| Failure::InvalidPath)?;
    let mut segments = url.path_segments_mut().map_err(|_| Failure::InvalidPath)?;
    for part in path
        .strip_prefix('/')
        .ok_or(Failure::InvalidPath)?
        .split('/')
    {
        let part = if let Some(key) = super::path_ref(part) {
            values.get(key).ok_or(Failure::InvalidPath)?.as_str()
        } else {
            part
        };
        if !super::segment(part) {
            return Err(Failure::InvalidPath);
        }
        segments.push(part);
    }
    drop(segments);
    if url.path().len() > 2048 {
        return Err(Failure::InvalidPath);
    }
    Ok(url)
}

fn request_timeout() -> Duration {
    #[cfg(test)]
    if crate::session_journey_tests::in_child() {
        return crate::system_fixture::HANG_GUARD;
    }
    Duration::from_secs(5)
}

fn request(
    addr: SocketAddr,
    step: &Step,
    clients: &mut HashMap<String, Client>,
    values: &mut Values,
    result: &mut StepResult,
) -> Result<(), Failure> {
    let url = destination(addr, &step.path, values)?;
    let client = match clients.entry(step.client.clone()) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => e.insert(
            Client::builder()
                .cookie_store(true)
                .no_proxy()
                .redirect(Policy::none())
                .retry(reqwest::retry::never())
                .timeout(request_timeout())
                .build()
                .map_err(|_| Failure::Transport)?,
        ),
    };
    let request = match step.method {
        Method::Get => client.get(url),
        Method::Post => {
            let mut fields = vec![];
            for (key, field) in &step.fields {
                let val = match field {
                    Field::Literal(l) => l,
                    Field::From(k) => values.get(k).ok_or(Failure::Capture)?,
                };
                fields.push((key, val));
            }
            client.post(url).form(&fields)
        }
    };
    let started = Instant::now();
    let response = request.send().map_err(|e| {
        if e.is_timeout() {
            Failure::RequestTimeout
        } else {
            Failure::Transport
        }
    })?;
    let status = response.status().as_u16();
    result.status = Some(status);
    let headers = response.headers().clone();
    let mut bytes = Vec::new();
    response
        .take((BODY_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                Failure::RequestTimeout
            } else {
                Failure::Transport
            }
        })?;
    if bytes.len() > BODY_LIMIT {
        return Err(Failure::ResponseLimit);
    }
    let elapsed = started.elapsed();
    let body = std::str::from_utf8(&bytes).map_err(|_| Failure::InvalidResponse)?;
    for check in &step.checks {
        use super::Assertion;
        // Each repeated field is independent (in particular, Set-Cookie
        // cannot be comma-joined). Count the authored check exactly once.
        let matches = |fields: &Values| {
            super::super::run_assertions(
                std::slice::from_ref(check),
                status,
                body,
                fields,
                Some(elapsed),
            )[0]
            .passed
        };
        let passed = match check {
            Assertion::HeaderExists(name)
            | Assertion::HeaderContains(name, _)
            | Assertion::HeaderEquals(name, _) => headers.get_all(name).iter().any(|value| {
                value.to_str().is_ok_and(|v| {
                    matches(&Values::from([(name.to_ascii_lowercase(), v.to_owned())]))
                })
            }),
            _ => matches(&Values::new()),
        };
        if passed {
            result.passed_assertions += 1;
        } else {
            result.failed_assertions += 1;
        }
    }
    if result.failed_assertions != 0 {
        return Err(Failure::Assertion);
    }
    for (key, capture) in &step.captures {
        let value = match capture {
            Capture::Form(id, name) => form_field(body, id, name),
            Capture::Json(pointer) => json_scalar(body, pointer),
        }
        .filter(|value| !value.is_empty() && value.len() <= VALUE_LIMIT)
        .ok_or(Failure::Capture)?;
        values.insert(key.clone(), value);
    }
    Ok(())
}

fn form_field(body: &str, id: &str, name: &str) -> Option<String> {
    use scraper::{Html, Selector};
    let document = Html::parse_document(body);
    let forms = Selector::parse("form").ok()?;
    let inputs = Selector::parse("input").ok()?;
    let mut matches = document.select(&forms).filter(|f| f.attr("id") == Some(id));
    let form = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let mut fields = form
        .select(&inputs)
        .filter(|i| i.attr("name") == Some(name));
    let field = fields.next()?;
    if fields.next().is_some()
        || field.attr("disabled").is_some()
        || field.attr("form").is_some_and(|owner| owner != id)
    {
        return None;
    }
    field.attr("value").map(str::to_owned)
}

// Deserializing straight to Value silently keeps the last duplicate key.
// Visit only the requested object path and reject ambiguous captures.
fn json_scalar(body: &str, pointer: &str) -> Option<String> {
    use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
    struct At<'a>(&'a str);
    impl<'de> DeserializeSeed<'de> for At<'_> {
        type Value = Option<String>;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            if !self.0.is_empty() {
                return d.deserialize_map(self);
            }
            use serde::Deserialize;
            use serde_json::Value;
            Ok(match Value::deserialize(d)? {
                Value::String(s) => Some(s),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
        }
    }
    impl<'de> Visitor<'de> for At<'_> {
        type Value = Option<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let (key, rest) = self.0.split_once('/').unwrap_or((self.0, ""));
            let mut found = None;
            while let Some(name) = map.next_key::<String>()? {
                if name == key {
                    if found.is_some() {
                        return Err(serde::de::Error::custom("duplicate capture"));
                    }
                    found = Some(map.next_value_seed(At(rest))?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found.flatten())
        }
    }
    let mut d = serde_json::Deserializer::from_str(body);
    let value = At(pointer.strip_prefix('/')?).deserialize(&mut d).ok()?;
    d.end().ok()?;
    value
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn captures_are_unambiguous_and_cannot_change_the_origin() {
        let input = "<input name='t' value='a&amp;b'>";
        let form = format!("<form id='f'>{input}</form>");
        assert_eq!(form_field(&form, "f", "t").as_deref(), Some("a&b"));
        for html in [
            format!("{form}{form}"),
            format!("<form id=f>{input}{input}</form>"),
            form.replace("id='f'", "id='other'"),
            form.replace("<input", "<input form='other'"),
        ] {
            assert!(form_field(&html, "f", "t").is_none());
        }
        assert_eq!(
            json_scalar(r#"{"data":{"id":123}}"#, "/data/id").as_deref(),
            Some("123")
        );
        for json in [
            r#"{"id":1,"id":2}"#,
            r#"{"id":null}"#,
            r#"{"id":[]}"#,
            r#"{"id":"x"} {}"#,
        ] {
            assert_eq!(json_scalar(json, "/id"), None);
        }
        for id in [
            "..",
            ".",
            "//example.org",
            "%2F",
            "a/b",
            "?q",
            "a\\b",
            "\r\n",
        ] {
            let values = Values::from([("id".into(), id.into())]);
            assert!(destination(([127, 0, 0, 1], 8080).into(), "/{id}", &values).is_err());
        }
    }
}
