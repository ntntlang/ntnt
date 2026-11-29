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
fn subject(sql: &str, managed: &str) -> Option<(String, String)> {
    use sqlparser::{
        ast::{Ident, ObjectName, Statement},
        dialect::PostgreSqlDialect,
        keywords::Keyword,
        parser::Parser,
        tokenizer::{Token, Tokenizer},
    };
    fn qualified(n: &ObjectName) -> Option<(String, String)> {
        let id = |i: &Ident| {
            if i.value.is_empty() || i.value.len() > 63 || i.value.contains('\0') {
                return None;
            }
            match i.quote_style {
                None => Some(i.value.to_ascii_lowercase()),
                Some('"') => Some(i.value.clone()),
                _ => None,
            }
        };
        let [s, t] = n.0.as_slice() else { return None };
        Some((id(s.as_ident()?)?, id(t.as_ident()?)?))
    }
    if !sql
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"drop"))
    {
        return None;
    }
    let dialect = PostgreSqlDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize().ok()?;
    let bounded = tokens.len() <= super::analysis::PARSER_TOKEN_LIMIT;
    let mut p = Parser::new(&dialect)
        .with_recursion_limit(64)
        .with_tokens(tokens);
    let mut dropped = None;
    loop {
        while p.consume_token(&Token::SemiColon) {}
        if p.parse_keywords(&[Keyword::DROP, Keyword::TABLE, Keyword::IF, Keyword::EXISTS]) {
            if dropped.is_some() {
                return None;
            }
            dropped = Some(qualified(&p.parse_object_name(false).ok()?)?);
            let _ = p.parse_keyword(Keyword::RESTRICT);
        } else {
            // Ask only for the name here. PostgreSQL parses the complete
            // CREATE in replay even for options sqlparser doesn't understand.
            if let Some(name) = &dropped {
                if p.maybe_parse(|q| {
                    q.expect_keywords(&[Keyword::CREATE, Keyword::TABLE])?;
                    let _ = q.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
                    if qualified(&q.parse_object_name(false)?).as_ref() == Some(name) {
                        Ok(())
                    } else {
                        Err(sqlparser::parser::ParserError::ParserError(
                            "not the replacement".into(),
                        ))
                    }
                })
                .ok()?
                .is_some()
                {
                    return dropped;
                }
            }
            if !bounded || !managed_creation(&mut p, managed) {
                return None;
            }
        }
        if !p.consume_token(&Token::SemiColon) {
            return None;
        }
    }

    // Never search arbitrary SQL for a matching token sequence. Skip only a
    // parsed, analyzed declaration confined to the managed schema; no second
    // DROP, procedural body, CTAS or statement that can redirect the name.
    fn managed_creation(p: &mut Parser<'_>, managed: &str) -> bool {
        if !p.peek_keyword(Keyword::CREATE) {
            return false;
        }
        let Ok(stmt) = p.parse_statement() else {
            return false;
        };
        let name = match &stmt {
            Statement::CreateTable(t) => &t.name,
            Statement::CreateIndex(i) => &i.table_name,
            _ => return false,
        };
        qualified(name).is_some_and(|(s, _)| s == managed)
            && super::analysis::analyze(&stmt.to_string(), managed)
                .unknowns
                .is_empty()
    }
}

fn outside(inputs: &CapturedInputs, schema: &str) -> bool {
    schema != inputs.config.schema
        && !inputs.history_schemas.iter().any(|s| s == schema)
        && !matches!(schema, "information_schema" | "_ntnt" | "_ntnt_replay")
        && !schema.starts_with("pg_")
}

/// A runner that doesn't recheck constraint comments must not consume this approval.
pub(super) const FORMAT: &str = "postgresql-reviewed-replacement-v2";

pub(super) struct Heap {
    pub oid: u32,
    pub object: String,
    pub columns: String,
    pub constraints: String,
    /// Both catalog projections (relation and index) for each native index.
    pub index_keys: std::collections::BTreeSet<String>,
    /// The ordinary catalog omits constraint comments. Only the destructive
    /// approval needs these additional name-to-content hashes.
    pub constraint_comments: Option<Value>,
}

impl Heap {
    fn before_fingerprint(&self, image: &Catalog) -> String {
        json_digest(&(image, &self.constraint_comments))
    }

    fn image(&self, mut catalog: Catalog) -> Option<Catalog> {
        if !catalog.uncovered.is_empty()
            || !self
                .index_keys
                .iter()
                .all(|k| catalog.objects.contains_key(k))
        {
            return None;
        }
        catalog.objects.retain(|k, _| {
            k == &self.object
                || k.starts_with(&self.columns)
                || k.starts_with(&self.constraints)
                || self.index_keys.contains(k)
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
    let oid = pg.lock_replacement(e).await?;
    let (writer, versions) = pg.heap_versions(oid, None).await?;
    // Bracket dependency eligibility as well as the catalog read: not every
    // index catalog writer needs a conflicting lock on the heap.
    check_before(db, inputs, e, Some(oid)).await?;
    Ok(LockedHeap {
        oid,
        writer,
        versions,
    })
}

pub(super) async fn check_before(
    db: &Adapter,
    inputs: &CapturedInputs,
    e: &Replacement,
    locked_oid: Option<u32>,
) -> Result<()> {
    let Adapter::Postgres(pg) = db else {
        return Err(super::plan_state::invalid());
    };
    let stale = || {
        Diagnostic::new(
            "DB_PLAN_STALE",
            &format!(
                "The existing table {} no longer matches the reviewed replacement.",
                e.object
            ),
        )
        .with_objects(std::slice::from_ref(&e.object))
    };
    let heap = pg
        .reviewable_heap(&e.schema, &e.table)
        .await?
        .filter(|h| locked_oid.is_none_or(|oid| oid == h.oid) && h.object == e.object)
        .ok_or_else(stale)?;
    if !heap
        .inspect(db, inputs)
        .await?
        .is_some_and(|image| heap.before_fingerprint(&image) == e.before_fingerprint)
    {
        return Err(stale());
    }
    Ok(())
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
        let Some((schema, table)) = subject(&m.sql, &inputs.config.schema) else {
            continue;
        };
        if !outside(inputs, &schema) {
            continue;
        }
        let Some(heap) = pg.reviewable_heap(&schema, &table).await? else {
            continue;
        };
        if images.contains_key(&heap.object) || base.objects.contains_key(&heap.object) {
            continue;
        }
        let Some(catalog) = heap.inspect(db, inputs).await? else {
            continue;
        };
        let before_fingerprint = heap.before_fingerprint(&catalog);
        let object = heap.object;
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
            || subject(
                &inputs.migrations[e.position - 1].sql,
                &inputs.config.schema,
            ) != Some((e.schema.clone(), e.table.clone()))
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

pub(super) fn conflict(key: &String, source: &str, reason: &str) -> Diagnostic {
    let mut d = Diagnostic::new("DB_DRIFT", reason).with_objects(std::slice::from_ref(key));
    d.source = Some(source.into());
    d
}
