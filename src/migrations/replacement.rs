//! A reviewed existing heap is an input to its replacement, not evidence of managed history.
use super::{
    adapter::Adapter,
    inventory::{json_digest, CapturedInputs},
    model::Catalog,
    Diagnostic, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Replacement {
    pub position: usize,
    pub schema: String,
    pub table: String,
    pub object: String,
    pub before_fingerprint: String,
}

/// Only an explicit, non-cascading drop followed by creation under the same
/// qualified name can consume a before-image. Replay must independently find
/// the outside object at that boundary. Never infer intent from a name alone.
fn subject(sql: &str) -> Option<(String, String)> {
    use sqlparser::{
        dialect::PostgreSqlDialect,
        tokenizer::{Token, Tokenizer},
    };
    if !sql
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"drop"))
    {
        return None;
    }
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;
    let mut tokens = tokens
        .iter()
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .peekable();
    let kw = |t: Option<&Token>, s: &str| matches!(t,Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(s));
    let id = |t: &Token| match t {
        Token::Word(w) if !w.value.is_empty() && w.value.len() <= 63 && !w.value.contains('\0') => {
            match w.quote_style {
                None => Some(w.value.to_ascii_lowercase()),
                Some('"') => Some(w.value.clone()),
                _ => None,
            }
        }
        _ => None,
    };
    for word in ["DROP", "TABLE", "IF", "EXISTS"] {
        if !kw(tokens.next(), word) {
            return None;
        }
    }
    let schema = id(tokens.next()?)?;
    if tokens.next()? != &Token::Period {
        return None;
    }
    let table = id(tokens.next()?)?;
    if kw(tokens.peek().copied(), "RESTRICT") {
        tokens.next();
    }
    if tokens.next()? != &Token::SemiColon
        || !kw(tokens.next(), "CREATE")
        || !kw(tokens.next(), "TABLE")
        || id(tokens.next()?)? != schema
        || tokens.next()? != &Token::Period
        || id(tokens.next()?)? != table
    {
        return None;
    }
    Some((schema, table))
}

fn outside(inputs: &CapturedInputs, schema: &str) -> bool {
    schema != inputs.config.schema
        && !inputs.history_schemas.iter().any(|s| s == schema)
        && !matches!(schema, "information_schema" | "_ntnt" | "_ntnt_replay")
        && !schema.starts_with("pg_")
}

/// Prior binaries must not accept a plan whose execution requires the new lock.
pub(super) const FORMAT: &str = "postgresql-reviewed-replacement-v1";

pub(super) struct Heap {
    pub oid: u32,
    pub object: String,
    pub columns: String,
    pub constraints: String,
}

impl Heap {
    fn image(&self, mut catalog: Catalog) -> Option<Catalog> {
        if !catalog.uncovered.is_empty() {
            return None;
        }
        catalog.objects.retain(|k, _| {
            k == &self.object || k.starts_with(&self.columns) || k.starts_with(&self.constraints)
        });
        catalog
            .stored
            .retain(|k, _| catalog.objects.contains_key(k));
        if !catalog.objects.contains_key(&self.object)
            || catalog.objects.keys().any(|k| catalog.owned.contains(k))
        {
            return None;
        }
        catalog.owned.clear();
        catalog.owners.clear();
        Some(catalog)
    }
    pub async fn inspect(&self, db: &Adapter, inputs: &CapturedInputs) -> Result<Option<Catalog>> {
        Ok(self.image(
            db.catalog(
                &inputs.config.schema,
                &inputs.history_schemas,
                std::slice::from_ref(&self.object),
                &inputs.endpoint.role,
            )
            .await?,
        ))
    }
}

pub(super) struct LockedHeap {
    pub oid: u32,
    pub writer: i32,
    pub versions: Vec<String>,
}

pub(super) async fn lock_before(
    db: &Adapter,
    inputs: &CapturedInputs,
    e: &Replacement,
) -> Result<LockedHeap> {
    let Adapter::Postgres(pg) = db else {
        return Err(super::plan_state::invalid());
    };
    let heap = pg.lock_replacement(e).await?;
    let (writer, versions) = pg.heap_versions(heap.oid, None).await?;
    if !heap
        .inspect(db, inputs)
        .await?
        .is_some_and(|image| json_digest(&image) == e.before_fingerprint)
    {
        return Err(super::plan_state::catalog(inputs, e.position - 1, &[]));
    }
    Ok(LockedHeap {
        oid: heap.oid,
        writer,
        versions,
    })
}

pub(super) type Images = BTreeMap<String, (Replacement, Catalog)>;

pub(super) async fn capture(
    db: &Adapter,
    inputs: &CapturedInputs,
    applied: usize,
    base: &Catalog,
) -> Result<Images> {
    let mut images = Images::new();
    let Adapter::Postgres(pg) = db else {
        return Ok(images);
    };
    for (i, m) in inputs.migrations.iter().enumerate().skip(applied) {
        let Some((schema, table)) = subject(&m.sql) else {
            continue;
        };
        if !outside(inputs, &schema) {
            continue;
        }
        let Some(heap) = pg.reviewable_heap(&schema, &table, false).await? else {
            continue;
        };
        if images.contains_key(&heap.object) || base.objects.contains_key(&heap.object) {
            continue;
        }
        let Some(catalog) = heap.inspect(db, inputs).await? else {
            continue;
        };
        let object = heap.object;
        let before_fingerprint = json_digest(&catalog);
        images.insert(
            object.clone(),
            (
                Replacement {
                    position: i + 1,
                    schema,
                    table,
                    object,
                    before_fingerprint,
                },
                catalog,
            ),
        );
    }
    Ok(images)
}

pub(super) fn descriptor(
    inputs: &CapturedInputs,
    saved: &Value,
    base: usize,
) -> Result<Vec<Replacement>> {
    let plan = &saved["plan"];
    let Some(v) = plan["execution"].get("outside_replacements") else {
        return Ok(vec![]);
    };
    let invalid = super::plan_state::invalid;
    let entries: Vec<Replacement> = serde_json::from_value(v.clone()).map_err(|_| invalid())?;
    if inputs.config.engine != "postgresql"
        || plan.get("action").is_some()
        || entries.is_empty()
        || !entries.windows(2).all(|p| p[0].object < p[1].object)
    {
        return Err(invalid());
    }
    let mut positions = std::collections::BTreeSet::new();
    for e in &entries {
        let quoted = format!("\"{}\"", e.schema.replace('"', "\"\""));
        if !positions.insert(e.position)
            || ![&e.schema, &quoted]
                .iter()
                .any(|s| e.object == format!("{s}.relation:{}", e.table))
            || e.position <= base
            || e.position > inputs.migrations.len()
            || !outside(inputs, &e.schema)
            || subject(&inputs.migrations[e.position - 1].sql)
                != Some((e.schema.clone(), e.table.clone()))
            || !plan["execution"]["outside_objects"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == &e.object))
            || e.before_fingerprint.len() != 64
            || !e
                .before_fingerprint
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(invalid());
        }
    }
    Ok(entries)
}

pub(super) fn unsupported() -> Diagnostic {
    Diagnostic::new("DB_DRIFT", "No reviewed replacement boundary was established for this outside object. Only an explicit, non-cascading replacement of a covered ordinary table without independent dependents can bind an existing definition.")
}
