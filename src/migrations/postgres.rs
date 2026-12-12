//! Dedicated physical PostgreSQL sessions, bounded I/O and trusted catalog SQL.
//! Authored DDL/checks require closed validation; inspection uses only fixed catalog SQL.
use self::timeouts::work_classified;
use super::inventory::{Endpoint, Migration};
use super::work_policy::WorkPolicy;
use super::{Diagnostic, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::future::Future;
use std::time::Duration;
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, Config, NoTls, Row};

mod replacement;
mod replay_catalog;
mod restore;
mod scratch;
mod timeouts;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Apply the per-exchange deadline and expose only SQLSTATE, never server error payloads.
/// The owning adapter must discard its dedicated connection after cancellation/errors.
pub(crate) async fn bounded<T>(
    future: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
) -> Result<T> {
    bounded_for(IO_TIMEOUT, future).await
}
/// Authored scripts, index builds and migrator waits get a configured server
/// limit (see `inventory::Limits`); the client deadline sits this far above
/// it, so PostgreSQL reports the timeout before the client gives up.
const SERVER_LIMIT_MARGIN: Duration = Duration::from_secs(5);
/// The settings of the transaction each migration runs in, on the target
/// (`begin_migration`) and in scratch replay (`begin_replay_step`), after
/// `synchronous_commit`.
const MIGRATION_TRANSACTION: &str = "SET LOCAL search_path=pg_catalog; SET LOCAL row_security=off; SET LOCAL default_table_access_method=heap; SET LOCAL default_tablespace=''; SET LOCAL temp_tablespaces='';";
async fn bounded_for<T>(
    limit: Duration,
    future: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
) -> Result<T> {
    bounded_classified(limit, future, |_| None).await
}
/// `bounded_for`, letting `classify` explain a server error it recognizes
/// from fields that hold no server payload; any other is `driver_error`.
async fn bounded_classified<T>(
    limit: Duration,
    future: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
    classify: impl FnOnce(&tokio_postgres::Error) -> Option<Diagnostic>,
) -> Result<T> {
    match tokio::time::timeout(limit, future).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(classify(&e).unwrap_or_else(|| driver_error(&e))),
        Err(_) => Err(deadline_error()),
    }
}
/// What the server says of an extension a migration creates by name
/// (`analysis::created_extensions`), read before the migration runs.
struct ExtensionFacts {
    name: String,
    /// Only a superuser can create it: it is not trusted.
    untrusted: bool,
    installed: bool,
}
/// `DB_EXTENSION_PRIVILEGE` when `e` is PostgreSQL refusing to create (or
/// update) an extension for lack of privilege (#430). The routine that
/// raised it, unlike the message, is not translated. The server does not
/// say which statement failed, so this names one only when it can tell:
/// the error came from a top-level statement (no routine or `DO` context),
/// and replaying `created` in order with `facts` and `can_create` (whether
/// the role has CREATE on the database) predicts which one failed, with no
/// statement before it that could have failed otherwise (`CASCADE`,
/// `ALTER EXTENSION`). Never the server's message.
fn extension_privilege(
    e: &tokio_postgres::Error,
    created: &[(usize, String, bool)],
    facts: &[ExtensionFacts],
    can_create: bool,
) -> Option<Diagnostic> {
    let db = e.as_db_error()?;
    if db.code().code() != "42501" || db.routine() != Some("execute_extension_script") {
        return None;
    }
    let mut culprit = None;
    if db.where_().is_none() {
        let mut installed: Vec<&str> = facts
            .iter()
            .filter(|f| f.installed)
            .map(|f| f.name.as_str())
            .collect();
        for (number, name, exact) in created {
            if !exact {
                break;
            }
            let Some(f) = facts.iter().find(|f| f.name == *name) else {
                continue;
            };
            if installed.contains(&name.as_str()) {
                continue;
            }
            if f.untrusted || !can_create {
                culprit = Some((*number, name, f.untrusted));
                break;
            }
            installed.push(name);
        }
    }
    let rule = "A role that is not a superuser, such as the unprivileged roles that own NTNT's target and scratch databases, can create only trusted extensions (pg_trgm, citext, hstore, pgcrypto and uuid-ossp, for example), and only with CREATE privilege on the database; an untrusted extension, such as postgres_fdw, dblink or pg_stat_statements, needs a superuser.";
    let message = match culprit {
        Some((number, name, true)) => format!(
            "CREATE EXTENSION {name} (statement {number}) failed: PostgreSQL refused to create an untrusted extension for a role that is not a superuser (SQLSTATE 42501). {rule}"
        ),
        Some((number, name, false)) => format!(
            "CREATE EXTENSION {name} (statement {number}) failed: PostgreSQL refused to create a trusted extension for a role without CREATE privilege on the database (SQLSTATE 42501). {rule}"
        ),
        None => format!("CREATE EXTENSION (or ALTER EXTENSION ... UPDATE) failed for lack of privilege (SQLSTATE 42501) in a statement NTNT cannot attribute: a DO block or routine, a requirement that CASCADE installs, or an ALTER EXTENSION. {rule}"),
    };
    let mut d = Diagnostic::new("DB_EXTENSION_PRIVILEGE", &message);
    d.next_action = "A migration cannot create an untrusted extension: replay runs it as the unprivileged scratch role. Use a trusted extension if one serves, or remove the CREATE EXTENSION from the migration. For a trusted extension, give the role CREATE privilege on the database (an owner has it). See docs/DATABASE_MIGRATIONS.md, Extensions.".into();
    Some(d)
}
/// `DB_CHECK_ROW_SECURITY` when `e` is PostgreSQL refusing a check's read
/// because row-level security applies and checks read with
/// row_security=off: SQLSTATE 42501 raised by `check_enable_rls`. Another
/// permission failure (a missing SELECT privilege, say) has the same
/// SQLSTATE and stays `driver_error` (#457 review). The routine, unlike
/// the message, is not translated.
fn row_security_denial(e: &tokio_postgres::Error) -> Option<Diagnostic> {
    let db = e.as_db_error()?;
    if db.code().code() != "42501" || db.routine() != Some("check_enable_rls") {
        return None;
    }
    let mut d = Diagnostic::new(
        "DB_CHECK_ROW_SECURITY",
        "PostgreSQL refused a read of this check where row-level security applies to the role that reads, which does not bypass it (SQLSTATE 42501). Checks read with row_security=off so that no policy can silently filter what they see. A view reads as its owner, unless it has security_invoker, when it reads as the role that reads it.",
    );
    d.next_action = "As a superuser, give the role that reads the table BYPASSRLS (ALTER ROLE ... BYPASSRLS): the migration role, or the owner of a view without security_invoker that reads it, then plan, review and approve again; or change the check so that it does not read that table. A failed check rolls back its transaction, so nothing from it was committed; progress shows each migration's state. See docs/DATABASE_MIGRATIONS.md, Checks and row-level security.".into();
    Some(d)
}
/// The driver keeps unrecognized wire codes verbatim. Neither expose nor
/// classify that field until it is a complete SQLSTATE.
fn public_sqlstate(code: &str) -> Option<&str> {
    (code.len() == 5
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
    .then_some(code)
}
/// Expose only SQLSTATE, never server error payloads.
fn driver_error(e: &tokio_postgres::Error) -> Diagnostic {
    match e.code().and_then(|c| public_sqlstate(c.code())) {
        // A lock wait that hit lock_timeout, or a deadlock victim. Nothing was
        // committed; the caller may retry the whole migration transaction.
        Some(code @ ("55P03" | "40P01")) => Diagnostic::new(
            "DB_LOCK_CONFLICT",
            &format!("A lock was not granted in time (SQLSTATE {code})."),
        ),
        code => Diagnostic::new(
            "DB_POSTGRES",
            &format!(
                "PostgreSQL operation failed (SQLSTATE {}). Server details suppressed.",
                code.unwrap_or("unavailable")
            ),
        ),
    }
}
/// Never translate the position of an internal query into the submitted file.
fn script_statement(e: &tokio_postgres::Error, script: &str) -> Option<usize> {
    match e.as_db_error()?.position()? {
        tokio_postgres::error::ErrorPosition::Original(at) => {
            super::analysis::statement_at(script, *at as usize)
        }
        _ => None,
    }
}

/// Called only at the actual SQL exchange. The deferred-constraint check
/// can reject the migration too, but its command positions aren't the user's.
fn migration_error(
    e: &tokio_postgres::Error,
    script: Option<&str>,
    specific: Option<Diagnostic>,
) -> Option<Diagnostic> {
    let db = e.as_db_error()?;
    let code = public_sqlstate(db.code().code())?;
    // Positive evidence only. Cancellation, session loss, resource shortages,
    // unknown classes etc. do not establish that the candidate was rejected.
    let rejected =
        matches!(code.get(..2), Some("0A" | "22" | "23" | "42" | "44" | "P0")) || code == "55P04";
    let mut d = specific.unwrap_or_else(|| {
        let mut d = driver_error(e);
        let reason = match code {
            "42703" => Some("undefined column"),
            "42P01" => Some("undefined table"),
            "42883" => Some("undefined function or operator"),
            "42601" => Some("syntax error"),
            "42501" => Some("insufficient privilege"),
            "23505" => Some("unique constraint violation"),
            "23503" => Some("foreign key violation"),
            "23502" => Some("not-null violation"),
            "23514" => Some("check constraint violation"),
            "0A000" => Some("feature not supported"),
            _ => None,
        };
        if let Some(reason) = reason {
            d.message = format!("{reason} (SQLSTATE {code}).");
        }
        if let Some(n) = script.and_then(|sql| script_statement(e, sql)) {
            d.message = format!("Statement {n}: {}", d.message);
        }
        d
    });
    d.rejected_migration_sql = rejected;
    Some(d)
}

/// SQLSTATE 55P04: a statement used an enum value that `ALTER TYPE ... ADD
/// VALUE` added in the same transaction. Names the statement from the
/// error's position, when PostgreSQL gives one, and the statements of
/// `script` that add enum values; the server's text is not shown.
fn new_enum_value(script: &str, statement: Option<usize>) -> Diagnostic {
    let uses = statement.map_or("A statement".to_owned(), |n| format!("Statement {n}"));
    let added = match super::analysis::enum_value_additions(script).as_slice() {
        [] => String::new(),
        [n] => format!(" This migration adds an enum value in statement {n}."),
        many => format!(
            " This migration adds enum values in statements {}.",
            many.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    Diagnostic::new(
        "DB_ENUM_VALUE_UNCOMMITTED",
        &format!("{uses} uses an enum value that ALTER TYPE ... ADD VALUE added in the same transaction (SQLSTATE 55P04).{added} PostgreSQL cannot use an enum value in the transaction that added it."),
    )
}
pub(super) fn isolation_required() -> Diagnostic {
    let mut d = Diagnostic::new("DB_REPLAY_ISOLATION_REQUIRED", "This replay needs a command outside a transaction. NTNT did not substitute different SQL or run it on the target.");
    d.next_action = "Run the same command in the private replay job: point its scratch secret at a fresh matching PostgreSQL instance and bind NTNT_DB_REPLAY_CLUSTER to the system identifier of the instance the job created. Discard that instance on every exit.".into();
    d
}
fn deadline_error() -> Diagnostic {
    Diagnostic::new(
        "DB_TIMEOUT",
        "Database connect/authentication/query deadline exceeded.",
    )
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(crate) struct Postgres {
    client: Client,
    timeouts: timeouts::NativeLimits,
    /// Only verified UTF-8 uses the tokenizer's character coordinates for
    /// non-ASCII input. SQL_ASCII counts bytes instead.
    utf8_positions: bool,
    task: tokio::task::JoinHandle<()>,
    /// sslmode, trust source and the TLS version this client negotiated,
    /// boxed, like `replay` and `extensions`, so that `Adapter`'s variants
    /// stay alike in size.
    transport: Box<Value>,
    tls_kx_group: Option<rustls::NamedGroup>,
    /// Set once `prepare_scratch` validated this session as scratch.
    scratch: std::sync::OnceLock<Box<ScratchScope>>,
    /// Reporting only: a verified job-owned instance may have committed its
    /// marker, even if prepare never received the acknowledgement.
    external_cleanup_required: std::sync::atomic::AtomicBool,
    /// The declared extensions (`[databases.<name>] extensions`, #430): a
    /// superuser installed them in the target and scratch databases, and
    /// inspection covers them wherever they are installed.
    extensions: Box<[String]>,
    /// What a scratch session's replay set up (see `scratch`), boxed so
    /// that `Adapter`'s variants stay alike in size.
    replay: Box<scratch::Replay>,
}
/// What a prepared scratch database held outside system schemas: the
/// managed schema, `public` and NTNT's replay marker. Objects that appear
/// outside the managed scope later are the replayed history's
/// (`outside_objects`).
struct ScratchScope {
    /// The outer job owns the entire cluster and discards it on every exit.
    isolated: bool,
    /// The schemas scratch was prepared with; the history did not create them.
    schemas: Vec<String>,
    /// The committed replay marker, as each replayed migration must leave it.
    marker: scratch::Marker,
    /// Shared state the scratch role could change (`scratch::SHARED_STATE`),
    /// as each replayed migration must leave it.
    shared: String,
    /// Objects of other roles scratch held before the first migration;
    /// replayed migrations may add none.
    foreign: Vec<String>,
    /// A replay that never finished, whose leftovers prepare cleaned up.
    recovered: Option<Value>,
}
/// The managed scope: the managed schema first, then the schemas the
/// history creates.
fn scope(schema: &str, extra: &[String]) -> Vec<String> {
    std::iter::once(schema.to_owned())
        .chain(extra.iter().cloned())
        .collect()
}
/// Objects a diagnostic lists at most; its message gives the full count.
const LISTED_OBJECTS: usize = 100;
/// `DB_OUTSIDE_SCOPE` for `migration`, naming `objects`: what it would do
/// in `_ntnt` or a PostgreSQL system schema.
fn protected_schema(migration: &Migration, message: &str, mut objects: Vec<String>) -> Diagnostic {
    let total = objects.len();
    objects.truncate(LISTED_OBJECTS);
    let count = if total > LISTED_OBJECTS {
        format!(" The first {LISTED_OBJECTS} of {total} are listed.")
    } else {
        String::new()
    };
    let mut d = Diagnostic::new(
        "DB_OUTSIDE_SCOPE",
        &format!("{message} The _ntnt schema holds NTNT's migration ledger, _ntnt_replay marks a replay in scratch, and the pg_* and information_schema schemas belong to PostgreSQL, so migrations may not act on them.{count}"),
    )
    .with_objects(&objects);
    d.source = Some(migration.name.clone());
    d
}
impl Drop for Postgres {
    fn drop(&mut self) {
        self.task.abort();
    } // Never return a possibly open session to a pool.
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Identity {
    pub cluster: String,
    pub database_oid: u32,
    pub database: String,
    pub role: String,
    pub version: i32,
    pub settings: Value,
    pub authority: Value,
    /// sslmode, trust source, the TLS version this client negotiated, and whether
    /// PostgreSQL reports its own session leg as SSL (`server_ssl`). Part of the
    /// plan binding: a plan made over TLS cannot run over a weaker transport.
    pub transport: Value,
    /// Observed for the report only. A change of key exchange group must not
    /// change an approved plan or obstruct reconciliation of an old attempt.
    #[serde(skip)]
    pub tls_kx_group: Option<rustls::NamedGroup>,
}
use super::model::{Catalog, History, HistoryEntry};

impl Identity {
    /// Whether the login role bypasses row-level security: it has BYPASSRLS
    /// or is a superuser. Neither attribute is inherited through membership.
    pub fn bypasses_row_security(&self) -> bool {
        self.authority["roles"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| {
                r["role"] == self.role.as_str()
                    && (r["bypassrls"] == true || r["superuser"] == true)
            })
    }
}

/// Small relational boundary: each adapter owns its native catalog and operation
/// capabilities. A driver alone does not confer migration support.
pub(crate) trait RelationalAdapter {
    /// Inspect `schema` and the `extra` schemas of the managed scope.
    /// `outside` lists the objects the history creates in other schemas, by
    /// catalog key; only they are inspected there (see `catalog_sql`).
    async fn catalog(
        &self,
        schema: &str,
        extra: &[String],
        outside: &[String],
        role: &str,
    ) -> Result<Catalog>;
    fn capabilities(version: i32) -> Value;
}
/// What reading the relations a check can reach could call through a
/// conversion (see `Postgres::check_purity`): one row per finding, the
/// relation's catalog key and why, for the first 20. `walk` follows each
/// column's type, starting at its top level (`runs` false: comparing with a
/// literal converts it to a domain's base type), and each type a view's
/// rules convert to (`runs` true): the types they depend on, and the
/// `RETURNING` types of SQL/JSON expressions, which no dependency records. Below an array's elements, a range's
/// bounds or a composite's attributes, a type's input runs (`runs` true), and
/// then a domain's constraints run, and so do those of the types they
/// convert to. pg_depend never records a builtin (pinned) function, so what
/// a domain's constraint calls is read from its stored expression; an
/// operator is followed to its function, and to its negator's and
/// commutator's, which the planner may use instead. A view that calls a
/// builtin converting values to a type given at run time
/// (`pg_input_is_valid`, `json_populate_record`, a type's input function)
/// counts while some domain's constraints call such code, since no
/// dependency says which type it reaches. A top-level composite is counted
/// too, though PostgreSQL 16-18 reject a literal compared with one (as an
/// anonymous record) before any input runs. "The history wrote" means
/// outside `pg_catalog` and not installed by an extension in the scope.
const CHECK_CONVERSION_CALLS: &str = r#"WITH RECURSIVE reach(rel) AS (
  SELECT c.oid FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1
  UNION
  SELECT d.refobjid FROM reach JOIN pg_catalog.pg_class v ON v.oid=reach.rel AND v.relkind='v'
  JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid
  JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::pg_catalog.regclass AND d.objid=r.oid AND d.refclassid='pg_catalog.pg_class'::pg_catalog.regclass),
-- A materialization's _RETURN query runs on refresh, not on a SELECT.
read_rules AS (SELECT r.* FROM pg_catalog.pg_rewrite r JOIN pg_catalog.pg_class c ON c.oid=r.ev_class
  WHERE r.ev_class IN (SELECT rel FROM reach) AND c.relkind<>'m'),
walk(rel, col, top, typ, runs) AS (
  (SELECT a.attrelid, a.attname::text, a.atttypid, a.atttypid, false FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
    WHERE c.oid IN (SELECT rel FROM reach) AND c.relkind IN ('r','p','v') AND a.attnum>0 AND NOT a.attisdropped
   UNION ALL
   SELECT r.ev_class, NULL, d.refobjid, d.refobjid, true FROM read_rules r
    JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::pg_catalog.regclass AND d.objid=r.oid AND d.refclassid='pg_catalog.pg_type'::pg_catalog.regclass
   UNION ALL
   SELECT r.ev_class, NULL, m[1]::oid, m[1]::oid, true FROM read_rules r
    CROSS JOIN LATERAL pg_catalog.regexp_matches(r.ev_action::text, ':typid (\d+)', 'g') m)
  UNION
  SELECT w.rel, w.col, w.top, x.typ, w.runs OR x.below FROM walk w JOIN pg_catalog.pg_type t ON t.oid=w.typ
  CROSS JOIN LATERAL (
    SELECT t.typbasetype, false WHERE t.typtype='d'
    UNION ALL SELECT t.typelem, true WHERE t.typelem<>0
    UNION ALL SELECT a.atttypid, true FROM pg_catalog.pg_attribute a WHERE t.typrelid<>0 AND a.attrelid=t.typrelid AND a.attnum>0 AND NOT a.attisdropped
    UNION ALL SELECT g.rngsubtype, true FROM pg_catalog.pg_range g WHERE g.rngtypid=t.oid
    UNION ALL SELECT g.rngtypid, true FROM pg_catalog.pg_range g WHERE g.rngmultitypid=t.oid
    UNION ALL SELECT d.refobjid, true FROM pg_catalog.pg_constraint k
     JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_constraint'::pg_catalog.regclass AND d.objid=k.oid AND d.refclassid='pg_catalog.pg_type'::pg_catalog.regclass
     WHERE w.runs AND k.contypid=t.oid) x(typ, below)),
-- Operators a view's rules or a domain's constraints use, with the
-- negators and commutators the planner may put in their place.
used(kind, owner, root, op) AS (
  (SELECT 'v', r.ev_class, d.refobjid, d.refobjid FROM read_rules r
    JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::pg_catalog.regclass AND d.objid=r.oid AND d.refclassid='pg_catalog.pg_operator'::pg_catalog.regclass
   UNION ALL
   SELECT 'd', k.contypid, d.refobjid, d.refobjid FROM pg_catalog.pg_constraint k
    JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_constraint'::pg_catalog.regclass AND d.objid=k.oid AND d.refclassid='pg_catalog.pg_operator'::pg_catalog.regclass
    WHERE k.contypid<>0)
  UNION
  SELECT u.kind, u.owner, u.root, x.op FROM used u JOIN pg_catalog.pg_operator o ON o.oid=u.op
  CROSS JOIN LATERAL (VALUES (o.oprnegate), (o.oprcom)) x(op) WHERE x.op<>0),
-- What each domain's constraints call. pg_depend records no builtin
-- function, so calls are read from the stored expression.
calls(dom, fn) AS (
  SELECT k.contypid, m[1]::oid FROM pg_catalog.pg_constraint k CROSS JOIN LATERAL pg_catalog.regexp_matches(k.conbin::text, ':(?:funcid|opfuncid) (\d+)', 'g') m WHERE k.contypid<>0
  UNION ALL
  SELECT u.owner, o.oprcode FROM used u JOIN pg_catalog.pg_operator o ON o.oid=u.op WHERE u.kind='d'),
-- A routine the history wrote (outside pg_catalog, not an extension's in
-- the scope) or a volatile function.
unsafe(fn, why) AS (
  SELECT p.oid, CASE WHEN pn.nspname<>'pg_catalog' AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_depend e JOIN pg_catalog.pg_extension x ON x.oid=e.refobjid
    JOIN pg_catalog.pg_namespace xn ON xn.oid=x.extnamespace WHERE e.classid='pg_catalog.pg_proc'::pg_catalog.regclass AND e.objid=p.oid
    AND e.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND e.deptype='e' AND xn.nspname=ANY($2))
    THEN ' (a routine the history wrote)' WHEN p.provolatile='v' THEN ' (a volatile function)' END
  FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace pn ON pn.oid=p.pronamespace
  WHERE p.oid IN (SELECT fn FROM calls UNION SELECT o.oprcode FROM used u JOIN pg_catalog.pg_operator o ON o.oid=u.op)),
-- Builtins that convert values to a type given at run time (by name, as an
-- OID or as a record argument), which no dependency records: they can reach
-- any domain, so they count while some domain's constraints call one of
-- the functions above.
dynamic(fn) AS (
  SELECT p.oid FROM pg_catalog.pg_proc p WHERE p.pronamespace='pg_catalog'::pg_catalog.regnamespace
  AND p.proname=ANY('{pg_input_is_valid,pg_input_error_info,json_populate_record,json_populate_recordset,jsonb_populate_record,jsonb_populate_recordset,jsonb_populate_record_valid,record_in,record_recv,domain_in,domain_recv,array_in,array_recv,range_in,range_recv,multirange_in,multirange_recv}'::text[])
  AND EXISTS(SELECT 1 FROM calls c JOIN unsafe u ON u.fn=c.fn WHERE u.why IS NOT NULL)),
why(fn, txt) AS (
  SELECT fn, fn::pg_catalog.regprocedure::text||why FROM unsafe WHERE why IS NOT NULL
  UNION ALL
  SELECT fn, fn::pg_catalog.regprocedure::text||' (which converts values to a type given at run time, while domain constraints here call such functions)' FROM dynamic),
found(rel, what) AS (
  SELECT w.rel, CASE WHEN w.col IS NULL THEN 'converts values to '||pg_catalog.format_type(w.top,NULL)||', which runs'
    ELSE 'has column '||pg_catalog.quote_ident(w.col)||' of type '||pg_catalog.format_type(w.top,NULL)||', and converting a literal to that type runs' END
    ||' the constraints of domain '||pg_catalog.format_type(w.typ,NULL)||', which call '||y.txt
  FROM walk w JOIN pg_catalog.pg_type t ON t.oid=w.typ AND t.typtype='d' JOIN calls c ON c.dom=t.oid JOIN why y ON y.fn=c.fn WHERE w.runs
  UNION ALL
  SELECT u.owner, 'uses operator '||u.root::pg_catalog.regoperator::text||CASE WHEN u.op<>u.root THEN ', which the planner may replace with '||u.op::pg_catalog.regoperator::text ELSE '' END
    ||', whose function is '||y.txt FROM used u JOIN pg_catalog.pg_operator o ON o.oid=u.op JOIN why y ON y.fn=o.oprcode WHERE u.kind='v'
  UNION ALL
  SELECT r.ev_class, 'calls '||y.txt FROM read_rules r CROSS JOIN LATERAL pg_catalog.regexp_matches(r.ev_action::text, ':(?:funcid|opfuncid) (\d+)', 'g') m
   JOIN dynamic d ON d.fn=m[1]::oid JOIN why y ON y.fn=d.fn)
SELECT DISTINCT CASE WHEN rn.nspname=$1 THEN '' ELSE pg_catalog.quote_ident(rn.nspname)||'.' END||'relation:'||rc.relname,
  CASE WHEN rc.relkind='v' THEN 'view ' ELSE 'table ' END||pg_catalog.quote_ident(rn.nspname)||'.'||pg_catalog.quote_ident(rc.relname)||' '||f.what
FROM found f JOIN pg_catalog.pg_class rc ON rc.oid=f.rel JOIN pg_catalog.pg_namespace rn ON rn.oid=rc.relnamespace
ORDER BY 1, 2 LIMIT 20"#;

/// The column a check compares with an operator that the application would
/// resolve to a different one (see `Postgres::check_hazards`): $1 names the
/// column, $2/$3 the tables it can name, innermost first, $4/$5 every table
/// the check reads (used only when none of $2/$3 has such a column), $6 is
/// the managed schema and $7 the operator's name. A name that no table at
/// its levels has as a column is, as in PostgreSQL, the whole row of the
/// table it names, typed by that table's row type. One row per table: its
/// catalog key, its name, the column's type, the type in its domain
/// base-type chain the operator takes, and the operator.
const CHECK_OPERATOR_HAZARDS: &str = r#"WITH RECURSIVE named(ord, rel) AS (
  SELECT s.ord, c.oid FROM ROWS FROM (pg_catalog.unnest($2::text[]), pg_catalog.unnest($3::text[])) WITH ORDINALITY s(nsp, rel, ord)
  JOIN pg_catalog.pg_namespace n ON n.nspname=s.nsp JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=s.rel),
exact(rel, typ) AS (SELECT a.attrelid, a.atttypid FROM pg_catalog.pg_attribute a JOIN named ON named.rel=a.attrelid
  WHERE a.attname=$1 AND a.attnum>0 AND NOT a.attisdropped ORDER BY named.ord LIMIT 1),
cols(rel, typ) AS (SELECT rel, typ FROM exact
  UNION ALL
  SELECT a.attrelid, a.atttypid FROM ROWS FROM (pg_catalog.unnest($4::text[]), pg_catalog.unnest($5::text[])) t(nsp, rel)
  JOIN pg_catalog.pg_namespace n ON n.nspname=t.nsp JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.rel
  JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attname=$1 AND a.attnum>0 AND NOT a.attisdropped
  WHERE NOT EXISTS (SELECT 1 FROM exact)
  UNION ALL
  SELECT c.oid, c.reltype FROM named JOIN pg_catalog.pg_class c ON c.oid=named.rel
  WHERE c.relname=$1 AND NOT EXISTS (SELECT 1 FROM exact)),
chain(rel, top, typ) AS (SELECT rel, typ, typ FROM cols
  UNION ALL
  SELECT ch.rel, ch.top, t.typbasetype FROM chain ch JOIN pg_catalog.pg_type t ON t.oid=ch.typ WHERE t.typtype='d')
SELECT DISTINCT ON (rc.oid)
  CASE WHEN rn.nspname=$6 THEN '' ELSE pg_catalog.quote_ident(rn.nspname)||'.' END||'relation:'||rc.relname,
  pg_catalog.quote_ident(rn.nspname)||'.'||pg_catalog.quote_ident(rc.relname),
  pg_catalog.format_type(ch.top, NULL), pg_catalog.format_type(ch.typ, NULL), o.oid::pg_catalog.regoperator::text
FROM chain ch
JOIN pg_catalog.pg_type t ON t.oid=ch.typ JOIN pg_catalog.pg_namespace tn ON tn.oid=t.typnamespace
JOIN pg_catalog.pg_operator o ON o.oprname=$7 AND o.oprkind='b' JOIN pg_catalog.pg_namespace okn ON okn.oid=o.oprnamespace
JOIN pg_catalog.pg_type lt ON lt.oid=o.oprleft JOIN pg_catalog.pg_type rt ON rt.oid=o.oprright
JOIN pg_catalog.pg_class rc ON rc.oid=ch.rel JOIN pg_catalog.pg_namespace rn ON rn.oid=rc.relnamespace
WHERE okn.nspname<>'pg_catalog'
  AND (ch.typ IN (o.oprleft, o.oprright)
    OR (tn.nspname<>'pg_catalog' AND ((lt.typtype='p' AND lt.typname LIKE 'any%') OR (rt.typtype='p' AND rt.typname LIKE 'any%'))))
ORDER BY rc.oid, (o.oprleft=ch.typ AND o.oprright=ch.typ) DESC, ch.typ IN (o.oprleft, o.oprright) DESC, o.oid"#;

/// What an operand a check computes (`analysis::ComputedOperand`: $1 the
/// operator it meets, $2 what computes it, $3/$4 the tables of its query
/// level, innermost first, $5 the managed schema) may meet outside
/// pg_catalog (#457 review). Its type is one that a pg_catalog operator
/// named $2 returns (bigint for count(*), boolean for a Boolean
/// expression), so a binary operator named $1 in another schema that takes
/// such a type, as either operand, is one the application may use. One row
/// at most: the innermost table's catalog key and name (empty without one),
/// that type and the operator.
const CHECK_COMPUTED_HAZARDS: &str = r#"WITH results(typ) AS (
  SELECT p.oprresult FROM pg_catalog.pg_operator p JOIN pg_catalog.pg_namespace pn ON pn.oid=p.oprnamespace WHERE pn.nspname='pg_catalog' AND p.oprname=$2
  UNION SELECT 'pg_catalog.int8'::pg_catalog.regtype::pg_catalog.oid WHERE $2::text='count'
  UNION SELECT 'pg_catalog.bool'::pg_catalog.regtype::pg_catalog.oid WHERE $2::text='bool'),
named AS (SELECT n.nspname, c.relname FROM ROWS FROM (pg_catalog.unnest($3::text[]), pg_catalog.unnest($4::text[])) WITH ORDINALITY s(nsp, rel, ord)
  JOIN pg_catalog.pg_namespace n ON n.nspname=s.nsp JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=s.rel ORDER BY s.ord LIMIT 1)
SELECT coalesce((SELECT CASE WHEN nspname=$5 THEN '' ELSE pg_catalog.quote_ident(nspname)||'.' END||'relation:'||relname FROM named), ''),
  coalesce((SELECT pg_catalog.quote_ident(nspname)||'.'||pg_catalog.quote_ident(relname) FROM named), ''),
  pg_catalog.format_type(r.typ, NULL), o.oid::pg_catalog.regoperator::text
FROM results r JOIN pg_catalog.pg_operator o ON o.oprname=$1 AND o.oprkind='b' AND r.typ IN (o.oprleft, o.oprright)
JOIN pg_catalog.pg_namespace okn ON okn.oid=o.oprnamespace
WHERE okn.nspname<>'pg_catalog'
ORDER BY o.oid LIMIT 1"#;

/// Views a check reads ($1/$2, the tables it names), directly or through
/// other views, whose stored query calls a builtin that writes or takes
/// locks: one PostgreSQL marks parallel unsafe (nextval, setval, set_config,
/// txid_current, the lo_* functions and more), or an advisory-lock function
/// or pg_notify, which it marks only parallel restricted. pg_depend never
/// records a builtin (pinned) function, so calls are read from the rules'
/// stored expressions. $3 is the managed schema. One row per view and
/// function: the view's catalog key, its name and the function. A reached
/// materialization has no function here: its contents cannot be SHARE locked.
const CHECK_VIEW_READS: &str = r#"WITH RECURSIVE reach(rel) AS (
  SELECT c.oid FROM ROWS FROM (pg_catalog.unnest($1::text[]), pg_catalog.unnest($2::text[])) t(nsp, rel)
  JOIN pg_catalog.pg_namespace n ON n.nspname=t.nsp JOIN pg_catalog.pg_class c ON c.relnamespace=n.oid AND c.relname=t.rel
  UNION
  SELECT d.refobjid FROM reach JOIN pg_catalog.pg_class v ON v.oid=reach.rel AND v.relkind='v'
  JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid
  JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::pg_catalog.regclass AND d.objid=r.oid AND d.refclassid='pg_catalog.pg_class'::pg_catalog.regclass)
SELECT DISTINCT CASE WHEN n.nspname=$3 THEN '' ELSE pg_catalog.quote_ident(n.nspname)||'.' END||'relation:'||v.relname,
  pg_catalog.quote_ident(n.nspname)||'.'||pg_catalog.quote_ident(v.relname), p.oid::pg_catalog.regprocedure::text
FROM reach JOIN pg_catalog.pg_class v ON v.oid=reach.rel AND v.relkind='v' JOIN pg_catalog.pg_namespace n ON n.oid=v.relnamespace
JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid
CROSS JOIN LATERAL pg_catalog.regexp_matches(r.ev_action::text, ':(?:funcid|opfuncid) (\d+)', 'g') m
JOIN pg_catalog.pg_proc p ON p.oid=m[1]::oid
WHERE p.pronamespace='pg_catalog'::pg_catalog.regnamespace
  AND (p.proparallel='u' OR p.proname ~ '^pg_(try_)?advisory_' OR p.proname='pg_notify')
UNION ALL
SELECT CASE WHEN n.nspname=$3 THEN '' ELSE pg_catalog.quote_ident(n.nspname)||'.' END||'relation:'||v.relname,
  pg_catalog.quote_ident(n.nspname)||'.'||pg_catalog.quote_ident(v.relname), NULL::text
FROM reach JOIN pg_catalog.pg_class v ON v.oid=reach.rel AND v.relkind='m' JOIN pg_catalog.pg_namespace n ON n.oid=v.relnamespace
ORDER BY 1, 3 LIMIT 20"#;

impl Postgres {
    /// Open a dedicated session after checking explicit host, role, database and transport.
    /// The initial connection is read-only by default. Every TLS sslmode requires TLS from
    /// the server (no plaintext fallback); `disable` is plaintext for a trusted local transport.
    pub async fn connect(
        secret: &crate::interpreter::SecretValue,
        endpoint: &Endpoint,
    ) -> Result<Self> {
        let (connection, transport) = super::postgres_tls::split(secret.expose())?;
        let mut config: Config = connection.as_str().parse().map_err(|_| {
            Diagnostic::new(
                "DB_CONNECTION_CONFIG",
                "Invalid connection secret; details suppressed.",
            )
        })?;
        if config.get_dbname() != Some(&endpoint.database)
            || config.get_user() != Some(&endpoint.role)
            || config.get_hosts().len() != 1
            || config.get_options().is_some()
        {
            return Err(Diagnostic::new("DB_CONNECTION_CONFIG","Use one explicit host, the declared database/role, an explicit sslmode, and no startup options."));
        }
        let encrypted = transport.mode() != super::postgres_tls::Mode::Disable;
        if encrypted
            && !matches!(
                config.get_hosts().first(),
                Some(tokio_postgres::config::Host::Tcp(_))
            )
        {
            return Err(Diagnostic::new(
                "DB_CONNECTION_CONFIG",
                "TLS needs a TCP host name or address. A Unix-socket directory is a local transport: use sslmode=disable for it.",
            ));
        }
        if config.get_channel_binding() == tokio_postgres::config::ChannelBinding::Require {
            return Err(Diagnostic::new(
                "DB_CONNECTION_CONFIG",
                "channel_binding=require is not supported; sslmode=verify-full authenticates the server.",
            ));
        }
        // The TLS keywords were removed above, so set the mode explicitly:
        // tokio-postgres would otherwise default to `prefer`.
        config.ssl_mode(if encrypted {
            SslMode::Require
        } else {
            SslMode::Disable
        });
        config.connect_timeout(IO_TIMEOUT);
        config.application_name("ntnt-db-inspect-v1");
        let options = "-c default_transaction_read_only=on -c search_path=pg_catalog -c standard_conforming_strings=on -c row_security=off";
        if WorkPolicy::current() == WorkPolicy::Legacy {
            config.options(format!(
                "{options} -c statement_timeout=5000 -c lock_timeout=2000 -c idle_in_transaction_session_timeout=10000"
            ));
        } else {
            config.options(options);
        }
        let (connector, mut transport) = transport.connector().await?;
        let cancel_tls = connector.clone();
        let mut tls_kx_group = None;
        let (client, task, utf8_positions) = match connector {
            None => {
                let (client, connection) = bounded(config.connect(NoTls)).await?;
                let utf8_positions = connection.parameter("server_encoding") == Some("UTF8")
                    && connection.parameter("client_encoding") == Some("UTF8");
                let task = tokio::spawn(async move {
                    let _ = connection.await;
                });
                (client, task, utf8_positions)
            }
            Some(tls) => {
                let negotiated = tls.clone();
                let (client, connection) =
                    match tokio::time::timeout(IO_TIMEOUT, config.connect(tls)).await {
                        Ok(Ok(pair)) => pair,
                        Ok(Err(e)) => {
                            return Err(super::postgres_tls::classify(&e)
                                .unwrap_or_else(|| driver_error(&e)))
                        }
                        Err(_) => return Err(deadline_error()),
                    };
                let utf8_positions = connection.parameter("server_encoding") == Some("UTF8")
                    && connection.parameter("client_encoding") == Some("UTF8");
                let task = tokio::spawn(async move {
                    let _ = connection.await;
                });
                // What this client negotiated is the transport it controls; a
                // TLS-terminating proxy does not change it.
                let negotiated = negotiated.negotiated();
                transport["tls_version"] = json!(negotiated.version);
                tls_kx_group = negotiated.kx_group;
                (client, task, utf8_positions)
            }
        };
        let timeouts = timeouts::NativeLimits::configure_login(&client).await?;
        Ok(Self {
            timeouts,
            utf8_positions,
            client,
            task,
            transport: Box::new(transport),
            tls_kx_group,
            scratch: std::sync::OnceLock::new(),
            external_cleanup_required: false.into(),
            extensions: Box::default(),
            replay: Box::new(scratch::Replay::new(cancel_tls)),
        })
    }
    fn position_script<'a>(&self, script: &'a str) -> Option<&'a str> {
        (self.utf8_positions || script.is_ascii()).then_some(script)
    }
    /// This session with the declared `extensions` (see `extensions`).
    pub fn with_declared_extensions(mut self, extensions: &[String]) -> Self {
        self.extensions = extensions.into();
        self
    }
    pub async fn batch(&self, sql: &str) -> Result<()> {
        bounded(self.client.batch_execute(sql)).await
    }
    pub async fn rows(
        &self,
        sql: &str,
        args: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Vec<Row>> {
        let rows = bounded(self.client.query(sql, args)).await?;
        check_catalog_limit(rows.len())?;
        Ok(rows)
    }
    pub async fn begin_readonly(&self) -> Result<()> {
        self.batch("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path=pg_catalog; SET LOCAL row_security=off;").await
    }
    pub async fn commit(&self) -> Result<()> {
        self.commit_work("COMMIT", IO_TIMEOUT).await
    }
    async fn commit_work(&self, sql: &str, legacy_client_limit: Duration) -> Result<()> {
        let client_limit = match WorkPolicy::current() {
            WorkPolicy::Legacy => Some(legacy_client_limit),
            WorkPolicy::Operator(limit) => {
                // Keep the commit packet separate: a client timeout or lost
                // acknowledgement requires fresh ledger reconciliation.
                self.batch(&self.timeouts.statement("LOCAL", limit)).await?;
                limit.map(|l| l + SERVER_LIMIT_MARGIN)
            }
        };
        work_classified(client_limit, self.client.batch_execute(sql), |_| None).await
    }
    pub async fn rollback(&self) -> Result<()> {
        self.batch("ROLLBACK").await
    }
    /// Observe physical cluster/database identity, session settings and role authority.
    /// Reject endpoint mismatches or unsupported engine versions before trusting a plan.
    pub async fn identity(&self, endpoint: &Endpoint) -> Result<Identity> {
        let r = bounded(self.client.query_one(
            r#"
SELECT (pg_catalog.pg_control_system()).system_identifier::text, d.oid, d.datname::text,
       current_user::text, pg_catalog.current_setting('server_version_num')::integer,
       pg_catalog.jsonb_build_object('encoding',pg_catalog.pg_encoding_to_char(d.encoding),
          'collate',d.datcollate,'ctype',d.datctype,'locale_provider',d.datlocprovider,
          'collation_version',d.datcollversion,'locale',pg_catalog.to_jsonb(d)->>'datlocale',
          'icu_locale',pg_catalog.to_jsonb(d)->>'daticulocale',
          'standard_conforming_strings',pg_catalog.current_setting('standard_conforming_strings'),
          'timezone',pg_catalog.current_setting('TimeZone'),
          'date_style',pg_catalog.current_setting('DateStyle'),
          'interval_style',pg_catalog.current_setting('IntervalStyle'),
          'client_encoding',pg_catalog.current_setting('client_encoding'))
FROM pg_catalog.pg_database d WHERE d.datname=pg_catalog.current_database()
"#,
            &[],
        ))
        .await?;
        let authority=bounded(self.client.query_one(r#"
WITH RECURSIVE roles(oid) AS (
 SELECT oid FROM pg_catalog.pg_roles WHERE rolname=current_user
 UNION SELECT m.roleid FROM pg_catalog.pg_auth_members m JOIN roles r ON m.member=r.oid)
SELECT jsonb_build_object('database_owner',(SELECT pg_get_userbyid(datdba) FROM pg_catalog.pg_database WHERE datname=current_database()),
 'roles',(SELECT jsonb_agg(jsonb_build_object('role',r.rolname,'superuser',r.rolsuper,'createdb',r.rolcreatedb,'createrole',r.rolcreaterole,'inherit',r.rolinherit,'bypassrls',r.rolbypassrls,'replication',r.rolreplication) ORDER BY r.rolname) FROM pg_catalog.pg_roles r JOIN roles ON r.oid=roles.oid),
 'memberships',(SELECT jsonb_agg(jsonb_build_object('member',pg_get_userbyid(m.member),'role',pg_get_userbyid(m.roleid),'admin',m.admin_option,'inherit',pg_catalog.to_jsonb(m)->'inherit_option','set',pg_catalog.to_jsonb(m)->'set_option') ORDER BY pg_get_userbyid(m.member),pg_get_userbyid(m.roleid)) FROM pg_catalog.pg_auth_members m JOIN roles r ON m.member=r.oid))
"#,&[])).await?.get::<_,Value>(0);
        // The server's own view of this session. Directly connected it matches
        // the client; behind a TLS-terminating proxy or pooler it describes the
        // proxy's leg and can be false while the client connection is verified TLS.
        let server_ssl: bool = bounded(self.client.query_one(
            "SELECT s.ssl FROM pg_catalog.pg_stat_ssl s WHERE s.pid = pg_catalog.pg_backend_pid()",
            &[],
        ))
        .await?
        .get(0);
        let mut transport = Value::clone(&self.transport);
        if transport.get("tls_version").is_none() {
            transport["tls_version"] = Value::Null;
        }
        transport["server_ssl"] = json!(server_ssl);
        let identity = Identity {
            cluster: r.get(0),
            database_oid: r.get(1),
            database: r.get(2),
            role: r.get(3),
            version: r.get(4),
            settings: r.get(5),
            authority,
            transport,
            tls_kx_group: self.tls_kx_group,
        };
        if identity.database != endpoint.database || identity.role != endpoint.role {
            return Err(Diagnostic::new(
                "DB_WRONG_TARGET",
                "Connected database/role does not match the declared endpoint.",
            ));
        }
        if ![16, 17, 18].contains(&(identity.version / 10000)) {
            return Err(Diagnostic::new(
                "DB_ENGINE_VERSION",
                "Catalog adapter supports PostgreSQL 16–18 only.",
            ));
        }
        Ok(identity)
    }
    /// Read history only after validating the reserved ledger's physical shape and policies.
    /// Local unknown objects fail closed; unrelated global coverage gaps are reported
    /// separately and must not masquerade as corrupt migration history.
    pub async fn history(&self) -> Result<History> {
        // A target that holds NTNT's replay marker is, or was, a scratch
        // database: the next plan of the configuration whose scratch it is
        // would clean it up (#430).
        let marked: bool = self
            .rows(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname='_ntnt_replay')",
                &[],
            )
            .await?[0]
            .get(0);
        if marked {
            return Err(Diagnostic::new(
                "DB_TARGET_IS_SCRATCH",
                "The target database holds NTNT's replay marker, the schema _ntnt_replay: it is, or was, the scratch database of an NTNT configuration, whose next plan, status or verify may clean it up. Its history was not read, and nothing was changed.",
            )
            .with_objects(&["schema:_ntnt_replay".to_owned()]));
        }
        let ns = self
            .rows(
                "SELECT oid FROM pg_catalog.pg_namespace WHERE nspname='_ntnt'",
                &[],
            )
            .await?;
        if ns.is_empty() {
            return Ok(History {
                present: false,
                entries: vec![],
                scope: None,
            });
        }
        let rels = self.rows("SELECT c.oid,c.relname::text,c.relkind::text,c.relrowsecurity,c.relforcerowsecurity FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='_ntnt' AND c.relkind NOT IN ('i','S')",&[]).await?;
        let bad = || {
            Diagnostic::new("DB_LEDGER_UNKNOWN","Unrecognized, unreadable, or policy-filtered _ntnt ledger; explicit adoption/reconciliation is required.")
        };
        if rels.len() != 1
            || !["schema_migrations_v1", "schema_migrations_v2"]
                .contains(&rels[0].get::<_, String>(1).as_str())
            || rels[0].get::<_, String>(2) != "r"
            || rels[0].get::<_, bool>(3)
            || rels[0].get::<_, bool>(4)
        {
            return Err(bad());
        }
        let table: String = rels[0].get(1);
        let v2 = table == "schema_migrations_v2";
        self.batch(&format!(
            "LOCK TABLE ONLY _ntnt.{table} IN ACCESS SHARE MODE"
        ))
        .await
        .map_err(|_| bad())?;
        let attrs=self.rows("SELECT a.attname::text,a.atttypid,a.attnotnull FROM pg_catalog.pg_attribute a WHERE a.attrelid=$1 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum",&[&rels[0].get::<_,u32>(0)]).await?;
        let mut expected = vec![
            ("position", 20u32),
            ("id", 25),
            ("name", 25),
            ("checksum", 25),
            ("state", 25),
        ];
        if v2 {
            expected.extend([("logical_database", 25), ("managed_schema", 25)]);
        }
        if attrs.len() != expected.len()
            || attrs.iter().zip(expected).any(|(a, (n, t))| {
                a.get::<_, String>(0) != n || a.get::<_, u32>(1) != t || !a.get::<_, bool>(2)
            })
        {
            return Err(bad());
        }
        let checks=self.rows("SELECT c.oid=$1 AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity AND NOT c.relispartition AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_inherits WHERE inhrelid=c.oid) AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_rewrite WHERE ev_class=c.oid) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON c.relnamespace=n.oid WHERE n.nspname='_ntnt' AND c.oid=$1",&[&rels[0].get::<_,u32>(0)]).await?;
        if checks.len() != 1 || !checks[0].get::<_, bool>(0) {
            return Err(bad());
        }
        let ledger_scope = self
            .read_catalog("_ntnt", &[], &[], "", true)
            .await
            .map_err(|_| bad())?;
        if ledger_scope.uncovered.iter().any(|key| {
            ledger_scope
                .objects
                .get(key)
                .is_none_or(|object| object["external"] != true)
        }) {
            return Err(bad());
        }
        // Covered is not the same as expected: the reserved namespace holds only
        // the ledger heap and its own columns, constraints and indexes.
        if ledger_scope.objects.iter().any(|(key, object)| {
            object["external"] != true
                && !["schema:", "relation:", "column:", "constraint:", "index:"]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        }) {
            return Err(bad());
        }
        // The ledger is read only after its physical table and every dependent
        // index are known built-in objects. A SELECT on a view/RLS policy/custom
        // access method is not a pure history read.
        let safe = self.rows(r#"SELECT am.amname='heap' AND NOT EXISTS (
            SELECT 1 FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class ic ON ic.oid=i.indexrelid
            JOIN pg_catalog.pg_am ia ON ia.oid=ic.relam WHERE i.indrelid=c.oid AND
            (ia.amname<>'btree' OR i.indexprs IS NOT NULL OR i.indpred IS NOT NULL OR EXISTS (
              SELECT 1 FROM unnest(i.indclass) x JOIN pg_catalog.pg_opclass o ON o.oid=x
              JOIN pg_catalog.pg_namespace n ON n.oid=o.opcnamespace WHERE n.nspname<>'pg_catalog')))
            FROM pg_catalog.pg_class c JOIN pg_catalog.pg_am am ON am.oid=c.relam WHERE c.oid=$1"#,
            &[&rels[0].get::<_,u32>(0)]).await.map_err(|_| bad())?;
        if safe.len() != 1 || !safe[0].get::<_, bool>(0) {
            return Err(bad());
        }
        let rows=self.rows(&format!("SELECT position,pg_catalog.left(id,21),pg_catalog.left(name,256),pg_catalog.left(checksum,65),pg_catalog.left(state,32),octet_length(id)<=20 AND octet_length(name)<=255 AND octet_length(checksum)=64 AND octet_length(state)<=31 FROM ONLY _ntnt.{table} ORDER BY position LIMIT 10001"),&[]).await.map_err(|_| bad())?;
        let scope = if v2 {
            let scopes = self.rows("SELECT DISTINCT pg_catalog.left(logical_database,64),pg_catalog.left(managed_schema,64) FROM ONLY _ntnt.schema_migrations_v2 LIMIT 2", &[]).await?;
            if scopes.len() != 1 {
                return Err(bad());
            }
            Some(
                json!({"database":scopes[0].get::<_,String>(0),"schema":scopes[0].get::<_,String>(1)}),
            )
        } else {
            None
        };
        if rows.iter().any(|r| !r.get::<_, bool>(5)) {
            return Err(bad());
        }
        Ok(History {
            present: true,
            scope,
            entries: rows
                .into_iter()
                .map(|r| HistoryEntry {
                    position: r.get(0),
                    id: r.get(1),
                    name: r.get(2),
                    checksum: r.get(3),
                    state: r.get(4),
                })
                .collect(),
        })
    }
    pub async fn validate_execution_scope(
        &self,
        schema: &str,
        extra: &[String],
        outside: &[String],
    ) -> Result<()> {
        // A cross-scope dependent is not an owned object. Even non-cascading changes
        // are conservatively rejected rather than promising a transitive effect bound.
        // A table is tracked when it is in a schema of the managed scope or is
        // one the history creates elsewhere (`outside`, by catalog key). A
        // foreign key from an untracked table into a tracked one blocks
        // execution, whichever kind the tracked one is: a DELETE there could
        // cascade into rows nothing inspects. One between two tracked tables
        // does not.
        let incoming = self.rows("SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid=k.confrelid JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace JOIN pg_catalog.pg_class f ON f.oid=k.conrelid JOIN pg_catalog.pg_namespace fn ON fn.oid=f.relnamespace WHERE (n.nspname=ANY($1) OR quote_ident(n.nspname)||'.relation:'||c.relname=ANY($2)) AND fn.nspname<>ALL($1) AND quote_ident(fn.nspname)||'.relation:'||f.relname<>ALL($2))", &[&scope(schema, extra), &outside]).await?;
        if incoming[0].get::<_, bool>(0) {
            return Err(Diagnostic::new(
                "DB_EXTERNAL_DEPENDENCY",
                "Incoming foreign keys from outside the managed scope block execution.",
            ));
        }
        Ok(())
    }

    /// Acquire database-local ownership of the single reserved ledger namespace.
    /// This session lock survives per-migration commits. Drop discards the socket;
    /// it cannot leak into a pool. PostgreSQL lock_timeout bounds competing owners.
    /// A second migrator waits up to `wait` for the first, then gives up with a
    /// lock conflict: the statement and client deadlines sit above that wait.
    pub async fn own_migrations(&self, wait: Duration) -> Result<()> {
        self.batch(&self.timeouts.ownership(wait)).await?;
        let owned = bounded_for(
            wait + SERVER_LIMIT_MARGIN,
            self.client
                .query("SELECT pg_catalog.pg_advisory_lock(1853124212, 245)", &[]),
        )
        .await;
        self.batch(&self.timeouts.metadata("SESSION")).await?;
        owned.map(|_| ())
    }

    /// The advisory lock already serializes migrators. Each statement takes only
    /// the locks PostgreSQL requires for it, and a lock that is not granted
    /// within one second fails the attempt instead of queueing application
    /// queries behind it; the caller retries the whole transaction.
    pub async fn begin_migration(&self, _schema: &str) -> Result<()> {
        self.batch(&format!(
            "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE; SET LOCAL synchronous_commit=on; {MIGRATION_TRANSACTION} {}", self.timeouts.lock("LOCAL", Duration::from_secs(1))
        ))
        .await
    }

    /// Tables read by a migration's checks are locked in SHARE mode before the
    /// first check: writers wait, readers do not. READ COMMITTED takes each
    /// check's snapshot after this lock, so checked data cannot change under it.
    /// Without ONLY, a partitioned table's partitions are locked as well, so
    /// writes made directly to a partition also wait.
    pub async fn lock_for_checks(&self, tables: &[(String, String)]) -> Result<()> {
        for (schema, table) in tables {
            let relation = format!("{}.{}", quote(schema), quote(table));
            let sql = format!("LOCK TABLE {relation} IN SHARE MODE");
            bounded_classified(IO_TIMEOUT, self.client.batch_execute(&sql), |e| {
                (e.code()?.code() == "42809").then(|| Diagnostic::new("DB_CHECK_UNSUPPORTED",
                    &format!("PostgreSQL cannot take the required SHARE lock on {relation}. Check an ordinary table or lockable view instead.")))
            }).await?;
        }
        Ok(())
    }

    /// Validity of an index in the managed schema, or None if absent.
    pub async fn index_validity(&self, schema: &str, name: &str) -> Result<Option<bool>> {
        Ok(self
            .rows("SELECT i.indisvalid FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid=i.indexrelid JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=$2", &[&schema, &name])
            .await?
            .first()
            .map(|r| r.get(0)))
    }
    /// Run statements outside any transaction. The session is read-only by
    /// default; lift that only for this call. Uses replay's storage settings
    /// so the result matches the plan's catalog. Settings are restored on
    /// every path, and a build error is reported in preference to a restore
    /// error. A finite `limit` bounds the whole statement; `lock_limit`
    /// keeps contention bounded even when the operator did not cap the scan.
    async fn outside_transaction(
        &self,
        sql: &str,
        schema: &str,
        limit: Option<Duration>,
        lock_limit: Duration,
        source: Option<&str>,
        classify: impl FnOnce(&tokio_postgres::Error) -> Option<Diagnostic>,
    ) -> Result<()> {
        let result = async {
            self.batch(&format!(
                "SET default_transaction_read_only=off; SET search_path=pg_catalog,{}; SET default_tablespace=''; SET temp_tablespaces=''; {} {}",
                quote(schema),
                if WorkPolicy::current() == WorkPolicy::Legacy { "SET lock_timeout=0;".into() } else { self.timeouts.lock("SESSION", lock_limit) },
                self.timeouts.statement("SESSION", limit)
            ))
            .await?;
            if let Some(source) = source { super::operator::event("postgres_index_build", Some(source), Some(1)); }
            work_classified(
                limit.map(|l| l + SERVER_LIMIT_MARGIN),
                self.client.batch_execute(sql),
                classify,
            )
            .await
        }
        .await;
        let restored = self
            .batch(&format!("RESET default_tablespace; RESET temp_tablespaces; SET default_transaction_read_only=on; SET search_path=pg_catalog; {}", self.timeouts.metadata("SESSION")))
            .await;
        result.and(restored)
    }
    /// Build a reviewed CREATE INDEX CONCURRENTLY. It takes only SHARE UPDATE
    /// EXCLUSIVE, which does not block reads or writes. The scan and each lock
    /// wait have separate policies; a cleanup DROP is always bounded.
    pub async fn build_concurrent_index(
        &self,
        migration: &Migration,
        schema: &str,
        extra: &[String],
        limit: Duration,
    ) -> Result<()> {
        // Index expressions coerce values like any DDL; see execute_captured.
        self.reject_custom_casts(&scope(schema, extra))
            .await
            .map_err(|mut d| {
                d.source = Some(migration.name.clone());
                d
            })?;
        self.outside_transaction(
            &migration.sql,
            schema,
            WorkPolicy::current().statement(limit),
            limit,
            Some(&migration.name),
            |e| migration_error(e, self.position_script(&migration.sql), None),
        )
        .await
        .map_err(|mut d| {
            d.source = Some(migration.name.clone());
            d
        })
    }
    /// Whether a CREATE INDEX of this name is running in any session now.
    pub async fn index_building(&self, schema: &str, name: &str) -> Result<bool> {
        Ok(self
            .rows("SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p JOIN pg_catalog.pg_class c ON c.oid=p.index_relid JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=$2)", &[&schema, &name])
            .await?[0]
            .get(0))
    }
    /// Move a recorded `running` attempt to `applied`, or delete it. Exactly
    /// one row must change; anything else leaves the transaction to roll back.
    pub async fn resolve_attempt(&self, position: usize, applied: bool) -> Result<()> {
        let position = position as i64;
        let sql = if applied {
            "UPDATE _ntnt.schema_migrations_v2 SET state='applied' WHERE position=$1 AND state='running' RETURNING position"
        } else {
            "DELETE FROM _ntnt.schema_migrations_v2 WHERE position=$1 AND state='running' RETURNING position"
        };
        if self.rows(sql, &[&position]).await?.len() != 1 {
            return Err(Diagnostic::new(
                "DB_RECONCILE_MISMATCH",
                "The running attempt changed while it was being resolved; nothing was changed.",
            ));
        }
        Ok(())
    }
    /// A failed or interrupted concurrent build leaves an invalid index.
    pub async fn drop_invalid_index(
        &self,
        schema: &str,
        name: &str,
        limit: Duration,
    ) -> Result<()> {
        self.outside_transaction(
            &format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {}.{}",
                quote(schema),
                quote(name)
            ),
            schema,
            Some(limit), // Dropping an invalid index is cleanup, not a new build.
            limit,
            None,
            |_| None,
        )
        .await
    }
    /// Relation locks this transaction holds on managed tables: what the
    /// migration actually took, observed on the target before commit.
    pub async fn relation_locks(&self, schema: &str) -> Result<Value> {
        let rows = self.rows("SELECT c.relname::text, l.mode FROM pg_catalog.pg_locks l JOIN pg_catalog.pg_class c ON c.oid=l.relation JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE l.pid=pg_catalog.pg_backend_pid() AND l.locktype='relation' AND l.granted AND n.nspname=$1 AND c.relkind IN ('r','p') ORDER BY 1,2", &[&schema]).await?;
        Ok(json!(rows
            .iter()
            .map(|r| json!({"relation":r.get::<_, String>(0),"mode":r.get::<_, String>(1)}))
            .collect::<Vec<_>>()))
    }

    /// A readable legacy ledger is not a writable one. Only our scoped v2 heap,
    /// owned by this role and without defaults/triggers/rules/checks/FKs, may receive
    /// an INSERT. The reserved namespace supports one logical store per database.
    pub async fn writable_history(&self, database: &str, schema: &str) -> Result<History> {
        let history = self.history().await?;
        if !history.present {
            return Ok(history);
        }
        if history.scope != Some(json!({"database":database,"schema":schema})) {
            return Err(Diagnostic::new("DB_LEDGER_SCOPE", "Execution requires the scoped v2 ledger for this logical store/schema. Legacy or differently scoped history is read-only; no adoption is automatic."));
        }
        self.mutation_safe_ledger("schema_migrations_v2").await?;
        Ok(history)
    }
    async fn mutation_safe_ledger(&self, table: &str) -> Result<()> {
        let safe = self.rows(r#"SELECT n.nspowner=r.oid AND c.relowner=r.oid AND c.relpersistence='p'
          AND (SELECT count(*)=1 FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_index i ON i.indexrelid=k.conindid
               WHERE k.conrelid=c.oid AND k.contype='p' AND k.conkey=ARRAY[1]::smallint[]
               AND NOT k.condeferrable AND k.convalidated AND i.indisvalid AND i.indisready AND i.indislive)
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_attrdef WHERE adrelid=c.oid)
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_trigger WHERE tgrelid=c.oid)
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_rewrite WHERE ev_class=c.oid)
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_constraint WHERE conrelid=c.oid AND contype NOT IN ('p','n'))
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_attribute WHERE attrelid=c.oid AND (attisdropped OR attidentity<>'' OR attgenerated<>''))
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.aclexplode(coalesce(n.nspacl,pg_catalog.acldefault('n',n.nspowner))) a WHERE a.grantee<>r.oid)
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.aclexplode(coalesce(c.relacl,pg_catalog.acldefault('r',c.relowner))) a WHERE a.grantee<>r.oid)
          FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
          JOIN pg_catalog.pg_roles r ON r.rolname=current_user
          WHERE n.nspname='_ntnt' AND c.relname=$1"#, &[&table]).await?;
        if safe.len() != 1 || !safe[0].get::<_, bool>(0) {
            return Err(Diagnostic::new(
                "DB_LEDGER_UNSAFE",
                "Ledger is not a supported mutation-safe owned heap; no write was attempted.",
            ));
        }
        Ok(())
    }

    /// Import only the recognized, immutable, owned v1 ledger under native locks.
    /// Preserve every source identity/checksum; imported is not newly executed SQL.
    pub async fn import_legacy_history(&self, database: &str, schema: &str) -> Result<()> {
        let history = self.history().await?;
        if !history.present
            || history.scope.is_some()
            || history.entries.is_empty()
            || history.entries.iter().any(|e| e.state != "applied")
        {
            return Err(Diagnostic::new(
                "DB_ADOPTION_INPUT",
                "Only a recognized nonempty legacy v1 ledger can be imported.",
            ));
        }
        self.mutation_safe_ledger("schema_migrations_v1").await?;
        self.batch("ALTER TABLE _ntnt.schema_migrations_v1 RENAME TO schema_migrations_v2; ALTER TABLE _ntnt.schema_migrations_v2 ADD COLUMN logical_database text, ADD COLUMN managed_schema text;").await?;
        self.rows("UPDATE _ntnt.schema_migrations_v2 SET logical_database=$1,managed_schema=$2,state='imported'",&[&database,&schema]).await?;
        self.batch("ALTER TABLE _ntnt.schema_migrations_v2 ALTER COLUMN logical_database SET NOT NULL, ALTER COLUMN managed_schema SET NOT NULL").await?;
        Ok(())
    }

    /// Bootstrap only inside the first authorized migration transaction. Empty or
    /// unrecognized existing namespaces are never reset or automatically adopted.
    pub async fn record_migration(
        &self,
        migration: &Migration,
        position: usize,
        database: &str,
        schema: &str,
        present: bool,
    ) -> Result<()> {
        self.record_entry(
            &HistoryEntry {
                position: position as i64,
                id: migration.id.to_string(),
                name: migration.name.clone(),
                checksum: migration.checksum.clone(),
                state: "applied".into(),
            },
            database,
            schema,
            present,
        )
        .await
    }
    /// Insert a validated record inside the caller-owned migration transaction.
    /// Only an absent reserved ledger may be bootstrapped; eligibility is checked upstream.
    pub async fn record_entry(
        &self,
        entry: &HistoryEntry,
        database: &str,
        schema: &str,
        present: bool,
    ) -> Result<()> {
        if !present {
            self.batch("CREATE SCHEMA _ntnt; CREATE TABLE _ntnt.schema_migrations_v2 (position bigint NOT NULL PRIMARY KEY,id text NOT NULL,name text NOT NULL,checksum text NOT NULL,state text NOT NULL,logical_database text NOT NULL,managed_schema text NOT NULL)").await?;
        }
        self.rows("INSERT INTO _ntnt.schema_migrations_v2(position,id,name,checksum,state,logical_database,managed_schema) VALUES($1,$2,$3,$4,$5,$6,$7)", &[&entry.position,&entry.id,&entry.name,&entry.checksum,&entry.state,&database,&schema]).await?;
        Ok(())
    }

    /// Validate isolation, compatible settings and restricted ownership, then
    /// commit NTNT's replay marker and the managed schema (see `scratch`).
    /// From the replay lock on, which waits up to `wait` for another replay
    /// of this scratch database, the caller must end with `cleanup_scratch`
    /// on every success/error exit, or discard the session. A marker that an
    /// unfinished replay left is cleaned up first when nothing in scratch
    /// has another owner (`scratch_recovered` says so); anything else
    /// nonempty is refused, and never reset or adopted.
    pub async fn prepare_scratch(
        &self,
        target: &Identity,
        endpoint: &Endpoint,
        schema: &str,
        wait: Duration,
        isolated: bool,
    ) -> Result<Identity> {
        self.begin_readonly().await?;
        let identity = self.identity(endpoint).await?;
        if isolated
            && (target.cluster == identity.cluster
                || std::env::var("NTNT_DB_REPLAY_CLUSTER").as_deref()
                    != Ok(identity.cluster.as_str()))
        {
            return Err(isolation_required());
        }
        if target.cluster == identity.cluster && target.database_oid == identity.database_oid {
            return Err(Diagnostic::new("DB_SCRATCH_COLLISION","Scratch resolves to the deployment database, regardless of connection-string spelling."));
        }
        if target.role == identity.role {
            return Err(Diagnostic::new(
                "DB_SCRATCH_CREDENTIALS",
                "Scratch must use a separate role, not deployment credentials.",
            ));
        }
        let mismatch = Diagnostic::new("DB_SCRATCH_MISMATCH","Scratch engine version, encoding, locale and session settings must exactly match the target.");
        // A session takes these from the database's and role's settings,
        // which a replayed migration may change and cleanup restores. A
        // replay that never finished may have left them changed: its
        // leftovers are recovered first (below), then the mismatch reported.
        let session_defaults = |settings: &Value| {
            let mut s = settings.clone();
            if let Some(o) = s.as_object_mut() {
                for key in ["timezone", "date_style", "interval_style"] {
                    o.remove(key);
                }
            }
            s
        };
        let mut deferred = None;
        if target.version != identity.version || target.settings != identity.settings {
            if isolated
                || target.version != identity.version
                || session_defaults(&target.settings) != session_defaults(&identity.settings)
            {
                return Err(mismatch);
            }
            deferred = Some(mismatch);
        }
        self.rollback().await?;
        // Scripts must see row-level security as the target role does. Scratch
        // may bypass RLS only when the target login role bypasses it (directly
        // or as a superuser); it never gains other elevated attributes.
        let target_bypasses_rls = target.bypasses_row_security();
        let _ = self.replay.bypass_rls.set(target_bypasses_rls);
        // Two replays of one scratch database never interleave: the second
        // waits here, before it reads what scratch holds.
        self.lock_scratch(wait).await?;
        // Recovery must see every row another session wrote into what an
        // unfinished replay left (`check_leftover_rows`): lock those tables
        // against writes before this transaction's snapshot, which its first
        // query takes, so that what committed before is visible and nothing
        // commits there until it ends.
        let mut leftovers: Vec<String> = self
            .rows(scratch::LEFTOVER_TABLES, &[])
            .await?
            .iter()
            .filter(|r| r.get::<_, bool>(4))
            .map(|r| r.get(0))
            .collect();
        if !isolated && self.rows("SELECT EXISTS (SELECT FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='_ntnt_replay' AND c.relname='replay_v1' AND c.relkind='r' AND c.relowner=(SELECT oid FROM pg_catalog.pg_roles WHERE rolname=current_user))", &[]).await?[0].get::<_,bool>(0) {
            leftovers.push("_ntnt_replay.replay_v1".into());
        }
        self.batch("BEGIN ISOLATION LEVEL REPEATABLE READ READ WRITE; SET LOCAL search_path=pg_catalog; SET LOCAL default_table_access_method=heap; SET LOCAL default_tablespace=''; SET LOCAL temp_tablespaces='';").await?;
        if !leftovers.is_empty() {
            let only: Vec<String> = leftovers.iter().map(|t| format!("ONLY {t}")).collect();
            self.batch(&format!("LOCK TABLE {} IN SHARE MODE", only.join(", ")))
                .await
                .map_err(|d| {
                    if d.code == "DB_LOCK_CONFLICT" {
                        Diagnostic::new(
                            "DB_SCRATCH_BUSY",
                            "Scratch holds tables that a replay which never finished left there, and another session held a lock on one of them for 2 seconds, so it may be writing there. Nothing in scratch was changed.",
                        )
                    } else {
                        d
                    }
                })?;
        }
        if let Some(mut mismatch) = deferred {
            if self
                .recover_leftovers(&identity.cluster, identity.database_oid)
                .await?
                .is_some()
            {
                // Unlike normal prepare below, this path commits without creating
                // a new marker. Apply the same post-removal emptiness checks.
                self.check_empty(target_bypasses_rls, None).await?;
                self.scratch_baseline().await?;
                scratch::check_event_storage(self).await?;
                self.batch("COMMIT").await?;
                mismatch.message.push_str(" Scratch held the leftovers of a replay that never finished, which NTNT cleaned up first, restoring the scratch database's and role's settings for new sessions: rerun.");
            }
            return Err(mismatch);
        }
        // Cleaned up in this transaction, so a refusal below keeps the
        // leftovers, and their marker, as they were.
        let recovered = if isolated {
            None // Never recover, adopt or reset a job-owned instance: require it empty.
        } else {
            self.recover_leftovers(&identity.cluster, identity.database_oid)
                .await?
        };
        self.check_empty(target_bypasses_rls, Some(schema)).await?;
        let (public, shared, foreign) = self.scratch_baseline().await?;
        self.check_cleanable(public.oid).await?;
        self.create_marker(&public, &identity.cluster, identity.database_oid)
            .await?;
        // `public` already exists (and was just verified empty); any other
        // managed schema is created and committed with the marker.
        if schema != "public" {
            self.batch(&format!("CREATE SCHEMA \"{schema}\";")).await?;
        }
        // Scratch holds nothing else, so whatever appears outside the managed
        // scope from here on is the replayed history's (`outside_objects`).
        // It has no _ntnt either: a replayed migration that creates one is
        // refused (see execute_captured).
        let schemas = self
            .rows("SELECT n.nspname::text FROM pg_catalog.pg_namespace n WHERE n.nspname<>'information_schema' AND NOT starts_with(n.nspname,'pg_') ORDER BY 1", &[])
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect();
        let marker = self.own_marker().await?;
        // Recovery after a crash recovers only what this transaction and the
        // replay steps recorded writing (see `scratch`).
        if isolated {
            // An empty writer list can never authorize SQL recovery, including
            // by an older NTNT if someone later misconfigures this instance.
            self.replay.mark_external();
            self.external_cleanup_required
                .store(true, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.record_xids().await?;
        }
        if recovered.is_some() {
            scratch::check_event_storage(self).await?;
        }
        self.batch("COMMIT").await?;
        self.scratch
            .set(Box::new(ScratchScope {
                isolated,
                schemas,
                marker,
                shared,
                foreign,
                recovered,
            }))
            .map_err(|_| {
                Diagnostic::new("DB_SCRATCH_NOT_EMPTY", "Scratch was already prepared.")
            })?;
        Ok(identity)
    }
    /// The emptiness check of `prepare_scratch`, which cleanup runs again:
    /// an unprivileged, non-member owner role (`bypass_rls` as the target's
    /// role) and nothing but the empty stock `public`, system objects and
    /// the declared extensions (#430), each installed where it may be, with
    /// what they own. `schema` is the managed schema prepare creates, where
    /// no declared extension may be; cleanup has dropped it again.
    async fn check_empty(&self, bypass_rls: bool, schema: Option<&str>) -> Result<()> {
        let declared: &[String] = &self.extensions;
        // A superuser installs each declared extension here as on the target
        // (#430). One that is missing, or sits where NTNT keeps its ledger or
        // PostgreSQL its own objects, or in the schema this transaction
        // creates, is refused by name.
        for row in self
            .rows("SELECT x.name, n.nspname::text FROM pg_catalog.unnest($1::text[]) x(name) LEFT JOIN pg_catalog.pg_extension e ON e.extname=x.name LEFT JOIN pg_catalog.pg_namespace n ON n.oid=e.extnamespace ORDER BY 1", &[&declared])
            .await?
        {
            let (name, installed): (String, Option<String>) = (row.get(0), row.get(1));
            let message = match installed.as_deref() {
                None => format!("Scratch lacks the declared extension {name}. A superuser installs each extension in extensions = [...] in the scratch database too, at the target's version and in the target's schema."),
                Some(nsp) if nsp == "_ntnt" || nsp == "information_schema" || nsp.starts_with("pg_") => format!("The declared extension {name} is installed in schema {nsp} in scratch: declared extensions may live in any schema but _ntnt and PostgreSQL's own."),
                Some(nsp) if Some(nsp) == schema && schema != Some("public") => format!("The declared extension {name} is installed in the managed schema {nsp} in scratch, which replay creates: install it in public or another schema, in both databases."),
                Some(_) => continue,
            };
            let mut d = Diagnostic::new("DB_SCRATCH_MISMATCH", &message);
            d.next_action = "As a superuser, install each declared extension in the scratch database with the target's version and schema (CREATE EXTENSION name VERSION 'v' SCHEMA s), then run the command again. See docs/DATABASE_MIGRATIONS.md, Extensions.".into();
            return Err(d);
        }
        // An extension nothing declares is named, with what to do about it.
        let undeclared: Vec<String> = self
            .rows("SELECT 'extension:'||e.extname FROM pg_catalog.pg_extension e WHERE e.extname<>'plpgsql' AND e.extname<>ALL($1::text[]) ORDER BY 1", &[&declared])
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect();
        if !undeclared.is_empty() {
            let names: Vec<&str> = undeclared
                .iter()
                .map(|k| k.trim_start_matches("extension:"))
                .collect();
            let mut d = Diagnostic::new(
                "DB_SCRATCH_NOT_EMPTY",
                &format!("Scratch holds the extension(s) {}, which [databases.<name>] extensions does not declare (its objects field names them). Scratch must be empty but for the declared extensions, which a superuser installs in both databases.", names.join(", ")),
            )
            .with_objects(&undeclared);
            d.next_action = format!("Either declare it in [databases.<name>] extensions and have a superuser install it on the target too, at the same version and in the same schema, or have a superuser drop it from the scratch database (DROP EXTENSION {}). Then run the command again.", names.join(", "));
            return Err(d);
        }
        // `public` and the declared extensions' schemas hold only what the
        // declared extensions own (`DECLARED_OWNED`). With none declared,
        // `public` is empty and no other schema exists, as before. Below,
        // inspection checks every kind of object in `public` by catalog key;
        // in the extensions' own schemas this query does, for each kind
        // replay would take for the history's work (`OUTSIDE_OBJECTS`).
        let r=bounded(self.client.query_one(&format!(r#"
WITH RECURSIVE {owned},
prepared AS (SELECT n.oid FROM pg_catalog.pg_namespace n WHERE n.nspname='public' OR n.oid IN (SELECT e.extnamespace FROM pg_catalog.pg_extension e WHERE e.extname=ANY($1::text[]))),
extension_schemas AS (SELECT oid FROM prepared WHERE oid NOT IN (SELECT n.oid FROM pg_catalog.pg_namespace n WHERE n.nspname='public'))
SELECT NOT (r.rolsuper OR r.rolcreatedb OR r.rolcreaterole OR r.rolreplication OR (r.rolbypassrls AND NOT $2))
 AND d.datdba=r.oid AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_auth_members WHERE member=r.oid)
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_event_trigger)
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_extension WHERE extname<>'plpgsql' AND extname<>ALL($1::text[]))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_default_acl)
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_foreign_server)
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname NOT IN ('public','information_schema') AND n.nspname NOT LIKE 'pg_%' AND n.oid NOT IN (SELECT oid FROM prepared))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_class c WHERE c.relnamespace IN (SELECT oid FROM prepared) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_class'::pg_catalog.regclass AND o.objid=c.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_proc p WHERE p.pronamespace IN (SELECT oid FROM prepared) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_proc'::pg_catalog.regclass AND o.objid=p.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_type t WHERE t.typnamespace IN (SELECT oid FROM prepared) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_type'::pg_catalog.regclass AND o.objid=t.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_operator x WHERE x.oprnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_operator'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_collation x WHERE x.collnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_collation'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_conversion x WHERE x.connamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_conversion'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_opclass x WHERE x.opcnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_opclass'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_opfamily x WHERE x.opfnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_opfamily'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_statistic_ext x WHERE x.stxnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_statistic_ext'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_ts_parser x WHERE x.prsnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_ts_parser'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_ts_template x WHERE x.tmplnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_ts_template'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_ts_config x WHERE x.cfgnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_ts_config'::pg_catalog.regclass AND o.objid=x.oid))
 AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_ts_dict x WHERE x.dictnamespace IN (SELECT oid FROM extension_schemas) AND NOT EXISTS(SELECT 1 FROM owned o WHERE o.classid='pg_catalog.pg_ts_dict'::pg_catalog.regclass AND o.objid=x.oid))
FROM pg_catalog.pg_roles r,pg_catalog.pg_database d WHERE r.rolname=current_user AND d.datname=pg_catalog.current_database()
"#, owned = super::catalog_sql::DECLARED_OWNED),&[&declared, &bypass_rls])).await?;
        if !r.get::<_, bool>(0) {
            return Err(if declared.is_empty() {
                scratch::not_empty()
            } else {
                Diagnostic::new(
                    "DB_SCRATCH_NOT_EMPTY",
                    "Scratch must be an empty disposable database owned by an unprivileged, non-member role, with no user objects, event triggers, extensions but the declared ones, or default grants; public and the declared extensions' schemas may hold only what those extensions own.",
                )
            });
        }
        // Inspection ignores what the declared extensions own there, by
        // catalog key (`Catalog::owned`).
        let public = self.catalog("public", &[], &[], "").await?;
        if !public.objects.contains_key("schema:public")
            || public
                .objects
                .keys()
                .any(|key| key != "schema:public" && !public.owned.contains(key))
            || public
                .uncovered
                .iter()
                .any(|key| !public.owned.contains(key))
        {
            return Err(Diagnostic::new("DB_SCRATCH_NOT_EMPTY","Scratch public namespace contains unsupported objects or cannot be fully inspected."));
        }
        Ok(())
    }
    /// The replay whose leftovers `prepare_scratch` cleaned up, if any.
    pub fn scratch_recovered(&self) -> Option<Value> {
        self.scratch.get().and_then(|s| s.recovered.clone())
    }
    pub fn external_cleanup_required(&self) -> bool {
        self.external_cleanup_required
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// In a prepared scratch database: what the replayed history created
    /// outside the managed scope (`schema` and the `extra` schemas the history
    /// creates), by catalog key (`OUTSIDE_OBJECTS`). Pass it to `catalog` so
    /// they are inspected. Empty in any other session.
    pub async fn outside_objects(&self, schema: &str, extra: &[String]) -> Result<Vec<String>> {
        let Some(scratch) = self.scratch.get() else {
            return Ok(vec![]);
        };
        // Routine keys spell argument types as the catalog's do.
        self.batch("SET LOCAL search_path=pg_catalog").await?;
        Ok(self
            .rows(
                super::catalog_sql::OUTSIDE_OBJECTS,
                &[&scope(schema, extra), &scratch.schemas, &self.extensions],
            )
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }
    /// Reject custom implicit/assignment casts database-wide before DDL:
    /// ordinary coercion could run them without appearing in the reviewed
    /// script. The casts of an extension installed in the managed `scope`
    /// (citext's, say) or declared (#430) are the extension's own code,
    /// which its version covers like its routines and operators, so they are
    /// allowed.
    async fn reject_custom_casts(&self, scope: &[String]) -> Result<()> {
        let declared: &[String] = &self.extensions;
        let casts: Vec<String> = self
            .rows("SELECT 'cast:'||pg_catalog.format_type(c.castsource,NULL)||' AS '||pg_catalog.format_type(c.casttarget,NULL) FROM pg_catalog.pg_cast c
 WHERE c.oid>=16384 AND c.castcontext IN ('i','a') AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid JOIN pg_catalog.pg_namespace en ON en.oid=e.extnamespace
 WHERE d.classid='pg_catalog.pg_cast'::pg_catalog.regclass AND d.objid=c.oid AND d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e' AND (en.nspname=ANY($1) OR e.extname=ANY($2)))
 ORDER BY 1 LIMIT 101", &[&scope, &declared])
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect();
        if !casts.is_empty() {
            return Err(Diagnostic::new(
                "DB_CHECK_UNSUPPORTED",
                "Custom implicit/assignment casts exist in this database outside the extensions installed in the managed scope; DDL coercions could run unreviewed code. Drop the casts its objects field names, or make them explicit.",
            )
            .with_objects(&casts));
        }
        Ok(())
    }
    /// Gate checks on the live catalog. A check names only managed-schema
    /// relations, and reading a view reads what its rules depend on, so the
    /// conditions hold for every relation a check can reach: the managed
    /// schema's, and transitively every relation a view among them reads, in
    /// any schema. Objects no check can reach leave checks alone. `extra` and
    /// `outside` scope the coverage check, as in every inspection.
    ///
    /// A column's type may also be one in the managed scope, or one the
    /// history created outside it (`outside`), which the
    /// coverage check has just found covered: an enum, a domain or composite
    /// type over covered types, or an extension's type. Reading or comparing
    /// such a value runs builtin code or the extension's own (covered by its
    /// version), and so do the casts of an extension in the scope. A
    /// domain's constraints run when a value is converted to the domain. The
    /// check grammar writes no casts, but comparing a column with a literal
    /// converts the literal to the column's type. For a domain that is its
    /// base type, so the domain's own constraints never run. An array's
    /// elements, a range's bounds and a composite's attributes, though, go
    /// through their own types' input, domain constraints included.
    /// `CHECK_CONVERSION_CALLS` refuses, by name, a reachable column whose
    /// type holds such a domain below its top level (through a top-level
    /// domain's base type too), and a reachable view that converts values to
    /// a type holding one at any level or uses an operator, when the domain's
    /// constraints or the operator call a routine the history wrote or a
    /// volatile function. Plain domains and domains with builtin-only
    /// constraints (a regular expression, say) stay allowed.
    pub async fn check_purity(
        &self,
        schema: &str,
        extra: &[String],
        outside: &[String],
    ) -> Result<()> {
        let catalog = self.catalog(schema, extra, outside, "").await?;
        if !catalog.uncovered.is_empty() {
            return Err(Diagnostic::new(
                "DB_CHECK_UNSUPPORTED",
                "Live objects exceed contract purity coverage.",
            ));
        }
        // A check names only managed-schema relations ($1). Reading a view
        // reads the relations its rules depend on, in any schema, so `reach`
        // follows views from there, transitively.
        let safe = self.rows(r#"WITH RECURSIVE reach(rel) AS (
            SELECT c.oid FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1
            UNION
            SELECT d.refobjid FROM reach JOIN pg_catalog.pg_class v ON v.oid=reach.rel AND v.relkind='v'
            JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid
            JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::regclass AND d.objid=r.oid AND d.refclassid='pg_catalog.pg_class'::regclass)
          SELECT NOT EXISTS (
          SELECT 1 FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
          WHERE c.oid IN (SELECT rel FROM reach) AND c.relkind='r'
          AND a.attnum>0 AND NOT a.attisdropped AND EXISTS(SELECT 1 FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace tn ON tn.oid=t.typnamespace WHERE t.oid=a.atttypid AND tn.nspname<>'pg_catalog' AND tn.nspname<>ALL($2)
            -- A type the history created outside the scope, which inspection
            -- covers by its key ($4): an array by its element type's, a
            -- composite type by its relation's (#457 review).
            AND coalesce((SELECT pg_catalog.quote_ident(rn.nspname)||CASE WHEN rt.typrelid<>0 THEN '.relation:'||rc.relname ELSE '.type:'||rt.typname END
              FROM pg_catalog.pg_type rt JOIN pg_catalog.pg_namespace rn ON rn.oid=rt.typnamespace LEFT JOIN pg_catalog.pg_class rc ON rc.oid=rt.typrelid
              WHERE rt.oid=CASE WHEN t.typelem<>0 AND t.typlen=-1 THEN t.typelem ELSE t.oid END),'')<>ALL($4::text[])))
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_cast k WHERE k.oid>=16384 AND k.castcontext IN ('i','a') AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid JOIN pg_catalog.pg_namespace en ON en.oid=e.extnamespace
            WHERE d.classid='pg_catalog.pg_cast'::pg_catalog.regclass AND d.objid=k.oid AND d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e' AND (en.nspname=ANY($2) OR e.extname=ANY($3::text[]))))
          -- A composite type holds no rows. A materialization is catalogued
          -- but checks cannot read it, directly or through a view (lock_for_checks, CHECK_VIEW_READS).
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_class c WHERE c.oid IN (SELECT rel FROM reach) AND c.relkind NOT IN ('r','p','i','I','S','v','m','c'))
          -- A check may read a view, and through it what the view reads.
          -- Views may only use builtin non-volatile functions, so reading one
          -- cannot write or take advisory locks.
          AND NOT EXISTS(SELECT 1 FROM pg_catalog.pg_class v
            JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::regclass AND d.objid=r.oid
            JOIN pg_catalog.pg_proc p ON d.refclassid='pg_catalog.pg_proc'::regclass AND p.oid=d.refobjid JOIN pg_catalog.pg_namespace pn ON pn.oid=p.pronamespace
            WHERE v.oid IN (SELECT rel FROM reach) AND v.relkind='v' AND (pn.nspname<>'pg_catalog' OR p.provolatile='v'))"#, &[&schema, &scope(schema, extra), &self.extensions, &outside]).await?;
        if !safe[0].get::<_, bool>(0) {
            return Err(Diagnostic::new(
                "DB_CHECK_UNSUPPORTED",
                "Live types, casts or view functions exceed the verified builtin contract subset.",
            ));
        }
        let calls = self
            .rows(CHECK_CONVERSION_CALLS, &[&schema, &scope(schema, extra)])
            .await?;
        if !calls.is_empty() {
            let mut objects: Vec<String> = calls.iter().map(|r| r.get(0)).collect();
            objects.dedup();
            let mut reasons: Vec<String> = calls.iter().take(3).map(|r| r.get(1)).collect();
            if calls.len() > 3 {
                reasons.push("and more".into());
            }
            return Err(Diagnostic::new(
                "DB_CHECK_UNSUPPORTED",
                &format!(
                    "Checks run no routine the history wrote and no volatile function, but the relations they can read could make them: {}. Give such a domain a constraint that uses only builtin non-volatile functions, or keep it at the top level of the column's type; a view must not convert values to it or use such an operator.",
                    reasons.join("; ")
                ),
            )
            .with_objects(&objects));
        }
        Ok(())
    }

    /// What stops a check from running as written (#456), found from the
    /// live catalog before any check of its phase runs.
    ///
    /// Checks resolve operators with search_path=pg_catalog, while the
    /// application's search path reaches the managed schema. When a column
    /// the check compares (`analysis::check_operands`), or a table's whole
    /// row, has a type, or a type in its domain base-type chain, that a
    /// binary operator of that name outside pg_catalog takes (for a type
    /// outside pg_catalog, also one that takes a polymorphic type), the
    /// application may use that operator and the check would not: citext's
    /// `=` compares case-insensitively, but a check would convert the column
    /// to text and compare with text's `=`, and pg_catalog has no
    /// `=(varchar,varchar)`, so an application finds `app.=(varchar,varchar)`
    /// first. The operator counts in any schema, because ntnt cannot know
    /// the application's search path. A view
    /// keeps the operators chosen when a migration created it, and an enum,
    /// domain, composite or array with no such operator resolves to the same
    /// pg_catalog operator either way, so those stay allowed.
    ///
    /// A check also must not read a view, directly or through other views,
    /// that calls a builtin that writes or takes locks, or reaches a
    /// materialization PostgreSQL does not SHARE-lock (`CHECK_VIEW_READS`).
    pub async fn check_hazards(&self, schema: &str, sql: &str) -> Result<Vec<super::CheckHazard>> {
        let (schemas, tables): (Vec<String>, Vec<String>) =
            super::analysis::check_tables(sql, schema)
                .into_iter()
                .unzip();
        let mut found = vec![];
        let mut seen = vec![];
        let (operands, computed) = super::analysis::check_operand_sets(sql, schema);
        for operand in operands {
            // `users = users` names one operand twice.
            let operand_key = (
                operand.column.clone(),
                operand.operator,
                operand.tables.clone(),
            );
            if seen.contains(&operand_key) {
                continue;
            }
            seen.push(operand_key);
            let (named_schemas, named): (Vec<String>, Vec<String>) =
                operand.tables.iter().cloned().unzip();
            for row in self
                .rows(
                    CHECK_OPERATOR_HAZARDS,
                    &[
                        &operand.column,
                        &named_schemas,
                        &named,
                        &schemas,
                        &tables,
                        &schema,
                        &operand.operator,
                    ],
                )
                .await?
            {
                found.push(super::CheckHazard::Operator {
                    key: row.get(0),
                    relation: row.get(1),
                    column: operand.column.clone(),
                    operator_name: operand.operator,
                    column_type: row.get(2),
                    base_type: row.get(3),
                    operator: row.get(4),
                });
            }
        }
        // What a check computes has no column's type (#457 review).
        for computed in computed {
            let (named_schemas, named): (Vec<String>, Vec<String>) =
                computed.tables.iter().cloned().unzip();
            for row in self
                .rows(
                    CHECK_COMPUTED_HAZARDS,
                    &[
                        &computed.operator,
                        &computed.computed_by,
                        &named_schemas,
                        &named,
                        &schema,
                    ],
                )
                .await?
            {
                found.push(super::CheckHazard::Computed {
                    key: row.get(0),
                    relation: row.get(1),
                    expression: computed.expression.clone(),
                    operator_name: computed.operator,
                    computed_by: computed.computed_by,
                    result_type: row.get(2),
                    operator: row.get(3),
                });
            }
        }
        for row in self
            .rows(CHECK_VIEW_READS, &[&schemas, &tables, &schema])
            .await?
        {
            let key = row.get(0);
            let view = row.get(1);
            found.push(match row.get(2) {
                Some(function) => super::CheckHazard::ViewWrites {
                    key,
                    view,
                    function,
                },
                None => super::CheckHazard::MaterializedRead { key, view },
            });
        }
        Ok(found)
    }

    /// What a check naming `tables` of the managed schema would read where
    /// row-level security applies to this session's role: those tables, and
    /// what views among them that this role owns read, transitively. Checks
    /// read with row_security=off so that no policy can silently filter
    /// them, and PostgreSQL refuses such a read (SQLSTATE 42501) instead of
    /// filtering it. `row_security_active` is PostgreSQL's own test: row
    /// security is enabled and the role neither bypasses it (BYPASSRLS or
    /// superuser) nor owns the table, unless the table forces it on its
    /// owner. Views another role owns read as that role and are not
    /// followed. A view's dependencies may include a relation it only names
    /// (a `regclass` constant), so only a relation the check names itself
    /// (`direct`) is certainly read. Each relation comes as its qualified
    /// name, its catalog key, whether it forces row security on its owner
    /// and whether the check names it.
    pub async fn row_security_blocked(
        &self,
        schema: &str,
        tables: &[String],
    ) -> Result<Vec<super::RowSecurity>> {
        if tables.is_empty() {
            return Ok(vec![]);
        }
        Ok(self
            .rows(
                r#"WITH RECURSIVE reach(rel) AS (
            SELECT c.oid FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=$1 AND c.relname=ANY($2)
            UNION
            SELECT d.refobjid FROM reach JOIN pg_catalog.pg_class v ON v.oid=reach.rel AND v.relkind='v' AND pg_catalog.pg_get_userbyid(v.relowner)=current_user
            JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid
            JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_rewrite'::regclass AND d.objid=r.oid AND d.refclassid='pg_catalog.pg_class'::regclass)
SELECT pg_catalog.quote_ident(n.nspname)||'.'||pg_catalog.quote_ident(c.relname),
            CASE WHEN n.nspname=$1 THEN '' ELSE pg_catalog.quote_ident(n.nspname)||'.' END||'relation:'||c.relname, c.relforcerowsecurity,
            n.nspname=$1 AND c.relname=ANY($2)
          FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
          WHERE c.oid IN (SELECT rel FROM reach) AND c.relrowsecurity AND pg_catalog.row_security_active(c.oid) ORDER BY 1"#,
                &[&schema, &tables],
            )
            .await?
            .iter()
            .map(|r| super::RowSecurity {
                relation: r.get(0),
                key: r.get(1),
forced: r.get(2),
                direct: r.get(3),
            })
            .collect())
    }

    /// Execute captured check bytes once; consume at most two rows and inspect
    /// types without displaying values. False/NULL/shape/type/error/timeout fail.
    /// On any failure the caller rolls back or discards this dedicated session.
    pub async fn check(&self, sql: &str, schema: &str) -> Result<()> {
        use futures_util::TryStreamExt;
        if !super::analysis::contract_supported(sql, schema) {
            return Err(Diagnostic::new(
                "DB_CHECK_UNSUPPORTED",
                "Checks require managed-schema-qualified tables and supported builtin expressions.",
            ));
        }
        // Relations are explicitly qualified by the validated contract grammar.
        // Only builtin functions/operators participate in unqualified lookup.
        let policy = WorkPolicy::current();
        let limit = policy.statement(IO_TIMEOUT);
        self.batch(&format!(
            "SET LOCAL search_path=pg_catalog; {}",
            self.timeouts.statement("LOCAL", limit)
        ))
        .await?;
        super::operator::event("postgres_check", None, None);
        let passed = work_classified(
            match policy {
                WorkPolicy::Legacy => Some(IO_TIMEOUT),
                WorkPolicy::Operator(limit) => limit.map(|l| l + SERVER_LIMIT_MARGIN),
            },
            async {
                let rows = self
                    .client
                    .query_raw(
                        sql,
                        std::iter::empty::<&(dyn tokio_postgres::types::ToSql + Sync)>(),
                    )
                    .await?;
                tokio::pin!(rows);
                let first = rows.try_next().await?;
                let second = rows.try_next().await?;
                Ok(first.is_some_and(|row| {
                    row.len() == 1
                        && row.columns()[0].type_() == &tokio_postgres::types::Type::BOOL
                        && row.try_get::<_, Option<bool>>(0).ok() == Some(Some(true))
                }) && second.is_none())
            },
            row_security_denial,
        )
        .await?;
        if policy != WorkPolicy::Legacy {
            self.batch(&self.timeouts.statement("LOCAL", Some(IO_TIMEOUT)))
                .await?;
        }
        if !passed {
            return Err(Diagnostic::new("DB_CHECK_FAILED", "Contract requires exactly one row containing one non-NULL Boolean true; values suppressed."));
        }
        Ok(())
    }

    /// Shared execution primitive: consumes captured bytes only, within a caller-
    /// owned transaction. Replay and authorized migration use exactly this
    /// primitive, each migration in its own transaction that commits.
    /// With a finite limit, the server bounds each statement and its deferred
    /// checks; the client allows `SERVER_LIMIT_MARGIN` beyond that limit for
    /// the whole batch. Without one, neither adds a cutoff. `extra` are the schemas
    /// the history creates, which belong to the managed scope.
    pub async fn execute_captured(
        &self,
        migration: &Migration,
        schema: &str,
        extra: &[String],
        limit: Duration,
    ) -> Result<()> {
        let analysis = super::analysis::analyze(&migration.sql, schema);
        if analysis.non_transactional
            && (!migration.requires.is_empty() || !migration.ensures.is_empty())
        {
            let mut d = Diagnostic::new("DB_REPLAY_UNSUPPORTED", "A CREATE INDEX CONCURRENTLY migration runs outside a transaction, so it cannot have requires/ensures checks. Put checks in a neighbouring migration.");
            d.source = Some(migration.name.clone());
            return Err(d);
        }
        let script = migration.sql.as_str();
        if super::analysis::unwritten_migration(script, "postgresql") {
            let mut d = super::empty_migration();
            d.source = Some(migration.name.clone());
            return Err(d);
        }
        if !analysis.replay_supported {
            let mut d = if analysis.unknowns.iter().any(|u| u == "USER_MAPPING") {
                user_mapping_refused()
            } else if analysis
                .unknowns
                .iter()
                .any(|u| u == super::analysis::ROLE_NAMED_SCHEMA)
            {
                let mut d = Diagnostic::new("DB_REPLAY_UNSUPPORTED", "This CREATE SCHEMA statement uses the connected role's name as the schema name. Scratch and target use different roles, so the schema names would not match.");
                d.next_action = "Give the schema an explicit name before AUTHORIZATION, for example: CREATE SCHEMA audit AUTHORIZATION CURRENT_USER;".into();
                d
            } else {
                Diagnostic::new("DB_REPLAY_UNSUPPORTED","Migration contains a statement that would end the migration transaction, change session identity or act outside this database; see analysis.unknowns.")
            };
            d.source = Some(migration.name.clone());
            return Err(d);
        }
        // Statements on other schemas run as written. Ones that act on NTNT's
        // ledger schema or a system schema are refused before anything runs:
        // they can be no-ops in scratch yet act on the target.
        let protected = super::analysis::protected_targets(&migration.sql);
        if !protected.is_empty() {
            let statements = protected
                .iter()
                .take(LISTED_OBJECTS)
                .map(|(number, name)| format!("statement {number} names {name}"))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(protected_schema(
                migration,
                &format!("Migration acts on _ntnt or a PostgreSQL system schema ({statements})."),
                protected.into_iter().map(|(_, name)| name).collect(),
            ));
        }
        if analysis.non_transactional {
            if !self.scratch.get().is_some_and(|s| s.isolated) {
                return Err(isolation_required());
            }
            // Only NTNT's preflight ran in the current step. End it first:
            // PostgreSQL must receive the same single top-level command as on
            // the target. Start a fresh inspection transaction afterwards.
            self.finish_replay_step(None).await?;
            let before = self.committed_shared_writes().await?;
            self.build_concurrent_index(migration, schema, extra, limit)
                .await?;
            if self.committed_shared_writes().await? != before {
                let mut d = Diagnostic::new("DB_REPLAY_UNSUPPORTED", "The command changed a protected shared PostgreSQL catalog on the disposable instance. No migration SQL ran on the target.");
                d.source = Some(migration.name.clone());
                return Err(d);
            }
            self.begin_replay_step().await?;
            return self.inspect_script_effects(migration).await;
        }
        // Migration SQL may call application routines; that is reviewed SQL.
        // A custom implicit/assignment cast planted elsewhere could instead run
        // unreviewed code during ordinary DDL coercion, so it still blocks.
        self.reject_custom_casts(&scope(schema, extra))
            .await
            .map_err(|mut d| {
                d.source = Some(migration.name.clone());
                d
            })?;
        // Creating an extension this role may not create fails with a bare
        // SQLSTATE 42501. Learn first which of the named ones are trusted,
        // so that the failure can say why (#430).
        let created = super::analysis::created_extensions(&migration.sql);
        let can_create = created.is_empty()
            || self
                .rows(
                    "SELECT pg_catalog.has_database_privilege(pg_catalog.current_database(),'CREATE')",
                    &[],
                )
                .await?[0]
                .get::<_, bool>(0);
        let facts = if created.is_empty() {
            vec![]
        } else {
            let names: Vec<&str> = created.iter().map(|(_, name, _)| name.as_str()).collect();
            self.rows("SELECT a.name::text, coalesce(v.superuser AND NOT v.trusted, false), a.installed_version IS NOT NULL FROM pg_catalog.pg_available_extensions a LEFT JOIN pg_catalog.pg_available_extension_versions v ON v.name=a.name AND v.version=a.default_version WHERE a.name::text=ANY($1::text[])", &[&names])
                .await?
                .iter()
                .map(|r| ExtensionFacts {
                    name: r.get(0),
                    untrusted: r.get(1),
                    installed: r.get(2),
                })
                .collect()
        };
        // pg_catalog is implicitly searched first when omitted, while CREATE
        // uses the first explicit namespace. Never let app objects shadow builtins.
        // Inspection and checks use row_security=off so a policy can never
        // silently filter what they read. Authored scripts run as the
        // application's migrations always have: with normal row security, so
        // seed rows into FORCE ROW LEVEL SECURITY tables obey their policies.
        let limit = WorkPolicy::current().statement(limit);
        self.batch(&format!(
            "SET LOCAL search_path=\"{schema}\"; SET LOCAL row_security=on; {}",
            self.timeouts.statement("LOCAL", limit)
        ))
        .await?;
        // Do not split on semicolons: PostgreSQL receives the captured full script.
        super::operator::event("postgres_script", Some(&migration.name), None);
        work_classified(
            limit.map(|l| l + SERVER_LIMIT_MARGIN),
            self.client.batch_execute(script),
            |e| {
                let specific = if e.code().map(|c| c.code()) == Some("55P04") {
                    Some(new_enum_value(
                        script,
                        self.position_script(script)
                            .and_then(|sql| script_statement(e, sql)),
                    ))
                } else {
                    extension_privilege(e, &created, &facts, can_create)
                };
                migration_error(e, self.position_script(script), specific)
            },
        )
        .await
        .map_err(|mut d| {
            d.source = Some(migration.name.clone());
            d
        })?;
        // Fire deferred constraint checks now, attributed to this migration,
        // rather than at the commit that follows it (on the target and in
        // scratch replay alike).
        work_classified(
            limit.map(|l| l + SERVER_LIMIT_MARGIN),
            self.client.batch_execute("SET CONSTRAINTS ALL IMMEDIATE"),
            |e| migration_error(e, None, None),
        )
        .await
        .map_err(|mut d| {
            d.source = Some(migration.name.clone());
            d
        })?;
        // On the target a migration's commit ends its SET LOCAL values, and
        // its plain SETs would carry into the next migration's session. Drop
        // both here so every migration starts from the connection's settings,
        // in replay and on the target alike, then restore NTNT's own.
        self.batch(&format!(
            "RESET ALL; {} SET LOCAL synchronous_commit=on; {MIGRATION_TRANSACTION} {}",
            self.timeouts.session_settings(),
            self.timeouts.lock("LOCAL", Duration::from_secs(1))
        ))
        .await?;
        self.inspect_script_effects(migration).await
    }

    async fn inspect_script_effects(&self, migration: &Migration) -> Result<()> {
        // Scratch was prepared without _ntnt. One a replayed migration created
        // (in a DO block, say) would let later statements that resolve there
        // replay while they act on the target's ledger.
        if self.scratch.get().is_some()
            && self
                .rows(
                    "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname='_ntnt')",
                    &[],
                )
                .await?[0]
                .get::<_, bool>(0)
        {
            return Err(protected_schema(
                migration,
                "Replaying this migration created the schema _ntnt.",
                vec!["schema:_ntnt".into()],
            ));
        }
        // The migration commits on scratch once it is inspected: refuse now
        // what cleanup could not undo (see `scratch`).
        if let Some(scope) = self.scratch.get() {
            self.refuse_lasting_effects(migration, scope).await?;
        }
        Ok(())
    }
}

/// Replace potentially sensitive deparsed definitions with identities before reporting.
/// Structural metadata remains available for object-level differences.
/// `DB_REPLAY_UNSUPPORTED` for a migration that creates, alters or drops a
/// user mapping (analysis `USER_MAPPING`, #430): it holds the credentials a
/// role uses on a foreign server, so it stays out of the history.
fn user_mapping_refused() -> Diagnostic {
    let mut d = Diagnostic::new(
        "DB_REPLAY_UNSUPPORTED",
        "Migration creates, alters or drops a user mapping (USER_MAPPING in analysis.unknowns). A user mapping holds the credentials a role uses on a foreign server and belongs to that role, so NTNT keeps user mappings out of migration histories, which are reviewed, recorded and replayed as plain text.",
    );
    d.next_action = "Remove the statement from the migration. Create the user mapping outside the history, as a DBA step on the target, with the credentials kept in the secrets provider rather than written into SQL. Not in scratch: it must hold no foreign server before replay, so it cannot hold a mapping either, and the history must replay without one (no migration may need a mapping to run, as IMPORT FOREIGN SCHEMA or a query on a foreign table does). NTNT does not inspect user mappings, so one created that way is neither drift nor uncovered.".into();
    d
}
fn protect_definitions(value: &mut Value) {
    // Engine-deparsed SQL may itself contain credentials (for example a view
    // invoking a remote database). Keep exact-byte identities, never literals or
    // comments, in reports. Structural metadata and object-level diffs remain.
    if let Value::Object(map) = value {
        for (key, v) in map {
            if matches!(
                key.as_str(),
                "definition"
                    | "dependencies"
                    | "default"
                    | "labels"
                    | "using"
                    | "check"
                    | "comment"
                    | "options"
                    | "partition_key"
                    | "partition_bound"
            ) && !v.is_null()
            {
                *v = json!({"sha256":super::inventory::json_digest(v),"redacted":true});
            }
        }
    }
}
/// Normalize only typed owner/grant fields for the explicitly mapped logical owner.
/// Preserve other principals and privileges; never rewrite arbitrary SQL or strings.
fn canonical_roles(value: &mut Value, role: &str) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if matches!(key.as_str(), "owner" | "grantor" | "grantee")
                    && v.as_str() == Some(role)
                {
                    *v = json!({"managed_role":true});
                } else {
                    canonical_roles(v, role);
                }
                if key == "grants" {
                    if let Value::Array(grants) = v {
                        grants.sort_by_key(Value::to_string);
                    }
                }
                // Policy role lists hold names, not owner/grant objects. A
                // policy created TO CURRENT_USER names scratch's role in the
                // plan and the target's role on execution.
                if key == "roles" {
                    if let Value::Array(roles) = v {
                        for r in roles.iter_mut() {
                            if r.as_str() == Some(role) {
                                *r = json!({"managed_role":true});
                            }
                        }
                        roles.sort_by_key(Value::to_string);
                    }
                }
            }
        }
        Value::Array(values) => {
            for v in values.iter_mut() {
                canonical_roles(v, role);
            }
        }
        _ => (),
    }
}
#[cfg(test)]
thread_local! {
    static CATALOG_VALUES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LIVE_SHAPE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn check_catalog_limit(count: usize) -> Result<()> {
    if count > 10_000 {
        Err(Diagnostic::new(
            "DB_CATALOG_LIMIT",
            "Inspection exceeded 10,000 rows per object class.",
        ))
    } else {
        Ok(())
    }
}

fn ambiguous_key(key: String) -> Diagnostic {
    Diagnostic::new(
        "DB_CATALOG_AMBIGUOUS",
        "Two catalog objects share one key; inspection is incomplete.",
    )
    .with_objects(&[key])
}

/// Exactly the value used by full inspection and stable prefix fingerprints.
fn catalog_value(kind: &str, mut value: Value, role: &str) -> (Value, Option<Value>) {
    #[cfg(test)]
    CATALOG_VALUES.with(|n| n.set(n.get() + 1));
    canonical_roles(&mut value, role);
    let (mut stable, mut stored) = restore::restore_stable(kind, value);
    protect_definitions(&mut stable);
    if let Some(v) = stored.as_mut() {
        protect_definitions(v);
    }
    (stable, stored)
}

impl RelationalAdapter for Postgres {
    fn capabilities(version: i32) -> Value {
        json!({"adapter":"postgresql-catalog-v1", "canonicalization_version":2,"server_version_num":version,
            "operations": {"catalog_inspection":"supported_subset", "transactional_script_replay":"per_migration_commits_on_scratch", "target_ddl":"exact_plan_transactional_scripts", "sql_contracts":"closed_builtin_select_subset", "concurrent_indexes":"lone_named_create_index_concurrently", "baseline_adoption":"reviewed_prefix_checkpoint"},
            "inspection": {"tables_columns_constraints_indexes":"definition_fingerprints_and_validity", "schema_relation_column_routine_grants":"canonical_role_names", "views_sequences_routines_triggers_policies_partitions":"definition_fingerprints", "materialized_views":"heap_definition_and_dependencies", "enums_domains_composite_types_operators_exclusion_constraints":"definition_fingerprints", "managed_schema_extensions":"version_covers_members", "range_and_base_types_external_dependencies_non_sql_routines":"unknown"},
            "guarantees": {"inspection_transaction":"repeatable_read_read_only", "execution_transaction":"read_committed_after_native_locks", "replay":"complete_transactional_scripts_in_empty_disposable_database", "atomic_target_ddl_checks_ledger":true}})
    }
    async fn catalog(
        &self,
        schema: &str,
        extra: &[String],
        outside: &[String],
        role: &str,
    ) -> Result<Catalog> {
        self.read_catalog(schema, extra, outside, role, false).await
    }
}

impl Postgres {
    async fn read_catalog(
        &self,
        schema: &str,
        extra: &[String],
        outside: &[String],
        role: &str,
        ledger: bool,
    ) -> Result<Catalog> {
        self.batch("SET LOCAL search_path=pg_catalog").await?;
        let scope = scope(schema, extra);
        let declared: &[String] = &self.extensions;
        let presence = if ledger && declared.is_empty() {
            Some(self.class_presence(schema).await?)
        } else {
            None
        };
        let mut catalog = Catalog::default();
        for (kind, sql) in super::catalog_sql::QUERIES {
            if replay_catalog::absent(&presence, kind) {
                continue;
            }
            // $1, $2, $3 and $4 as `catalog_sql` describes them.
            let rows = if presence.is_some() {
                // `history` consumes only the keys, coverage and external
                // flags. Keep the original projection for potentially
                // external objects. The schema, relations, columns, indexes
                // and constraints are always local in this single scope.
                let projection = if matches!(
                    *kind,
                    "schema" | "relation" | "column" | "index" | "constraint"
                ) {
                    "'{}'::jsonb"
                } else {
                    "jsonb_build_object('external',v->'external')"
                };
                let query =
                    format!("SELECT n,{projection},covered,qual FROM ({sql}) q(n,v,covered,qual)");
                self.catalog_rows(kind, &query, schema, &scope, outside)
                    .await?
            } else if super::catalog_sql::WITH_DECLARED_EXTENSIONS.contains(kind) {
                self.rows(sql, &[&schema, &scope, &outside, &declared])
                    .await?
            } else {
                self.rows(sql, &[&schema, &scope, &outside]).await?
            };
            for r in rows {
                let name: String = r.get(0);
                let supported: bool = r.get(2);
                let (value, stored) = catalog_value(kind, r.get(1), role);
                // Keys in the managed schema stay unqualified; keys anywhere
                // else lead with the quoted schema name.
                let key = match r.get::<_, Option<String>>(3) {
                    None => format!("{kind}:{name}"),
                    Some(qualifier) => format!("{qualifier}.{kind}:{name}"),
                };
                if !supported {
                    catalog.uncovered.push(key.clone());
                }
                if catalog.objects.contains_key(&key) {
                    return Err(ambiguous_key(key));
                }
                if let Some(stored) = stored {
                    catalog.stored.insert(key.clone(), stored);
                }
                catalog.objects.insert(key, value);
            }
        }
        if !catalog.objects.contains_key(&format!("schema:{schema}")) {
            catalog.uncovered.push(format!("schema_missing:{schema}"));
        }
        catalog.uncovered.sort();
        catalog.uncovered.dedup();
        if !declared.is_empty() {
            // The relations the declared extensions own in the scope, as
            // their keys are qualified: in the managed schema, none.
            let relations: Vec<(Option<String>, String, String, Option<String>)> = self
                .rows(
                    &format!("WITH RECURSIVE {}, by(classid, objid, extname) AS (SELECT d.classid, d.objid, e.extname::text FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid
   WHERE d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e' AND e.extname=ANY($1::text[])
  UNION SELECT d.classid, d.objid, b.extname FROM by b JOIN pg_catalog.pg_depend d ON d.refclassid=b.classid AND d.refobjid=b.objid WHERE d.deptype IN ('i','a'))
 SELECT CASE WHEN n.nspname<>$2::text THEN pg_catalog.quote_ident(n.nspname) END, c.relname::text, pg_catalog.quote_ident(c.relname),
  (SELECT CASE WHEN count(DISTINCT b.extname)=1 THEN min(b.extname) END FROM by b WHERE b.classid='pg_catalog.pg_class'::pg_catalog.regclass AND b.objid=c.oid)
 FROM pg_catalog.pg_class c JOIN owned o ON o.classid='pg_catalog.pg_class'::pg_catalog.regclass AND o.objid=c.oid JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=ANY($3::text[])", super::catalog_sql::DECLARED_OWNED),
                    &[&declared, &schema, &scope],
                )
                .await?
                .iter()
                .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
                .collect();
            for (key, value) in &catalog.objects {
                if let Some(owner) = declared_owner(key, value, declared, &relations) {
                    catalog.owned.insert(key.clone());
                    if let Some(owner) = owner {
                        catalog.owners.insert(key.clone(), owner);
                    }
                }
            }
        }
        Ok(catalog)
    }
}

/// Whether catalog object `key` (`value`) is owned by a declared extension
/// (#430), and by which when that is known: one of `declared` itself, a
/// member (inspection marks routines, types and other objects with their
/// extension), or one of its `relations` (qualifier, name, quoted name,
/// the extension whose member it is or depends on, when only one is) with
/// the columns, constraints, triggers, policies and rules that follow it.
fn declared_owner(
    key: &str,
    value: &Value,
    declared: &[String],
    relations: &[(Option<String>, String, String, Option<String>)],
) -> Option<Option<String>> {
    let is_declared = |name: &str| declared.iter().any(|d| d == name);
    if let Some(name) = key.strip_prefix("extension:") {
        return is_declared(name).then(|| Some(name.to_owned()));
    }
    if let Some(name) = value["extension"].as_str().filter(|name| is_declared(name)) {
        return Some(Some(name.to_owned()));
    }
    let mut owners = relations
        .iter()
        .filter(|(qualifier, name, quoted, _)| {
            let key = match qualifier {
                Some(qualifier) => match key.strip_prefix(&format!("{qualifier}.")) {
                    Some(key) => key,
                    None => return false,
                },
                None => key,
            };
            ["relation:", "index:", "view:", "sequence:"]
                .iter()
                .any(|kind| key.strip_prefix(kind) == Some(name.as_str()))
                || [
                    "column:",
                    "constraint:",
                    "trigger:",
                    "policy:",
                    "other:rule.",
                ]
                .iter()
                .any(|kind| key.starts_with(&format!("{kind}{quoted}.")))
        })
        .map(|(_, _, _, owner)| owner);
    let first = owners.next()?;
    Some(
        first
            .clone()
            .filter(|first| owners.all(|o| o.as_ref() == Some(first))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_sqlstate_accepts_only_the_complete_ascii_code() {
        for value in ["", "42", "427030", "42é0", "42abc", "42 03"] {
            assert_eq!(public_sqlstate(value), None);
        }
        for value in ["42703", "P0001", "ZZ999"] {
            assert_eq!(public_sqlstate(value), Some(value));
        }
    }
    #[test]
    fn grants_ignore_catalog_oid_order_but_preserve_privileges() {
        let mut a = json!({"grants":[{"grantee":"a","grantor":"a","privilege":"SELECT"},{"grantee":"PUBLIC","grantor":"a","privilege":"SELECT"}]});
        let mut b = json!({"grants":[{"grantee":"PUBLIC","grantor":"b","privilege":"SELECT"},{"grantee":"b","grantor":"b","privilege":"SELECT"}]});
        canonical_roles(&mut a, "a");
        canonical_roles(&mut b, "b");
        assert_eq!(a, b);
        b["grants"][0]["privilege"] = json!("DELETE");
        assert_ne!(a, b);
    }
    fn fixture_endpoint() -> Endpoint {
        Endpoint {
            connection_secret: "FIXTURE".into(),
            database: "app".into(),
            role: "app".into(),
        }
    }

    #[test]
    fn tls_modes_never_fall_back_to_plaintext() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        /// Only a hang reaches this: the client closes as soon as it reads 'N'.
        const HANG_GUARD: Duration = Duration::from_secs(60);
        // verify-ca needs a CA file. Any CA will do: no handshake starts below.
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        std::fs::write(&ca, params.self_signed(&key).unwrap().pem()).unwrap();
        // A backslash escapes in key/value secrets, so use forward slashes.
        let ca = ca.to_str().unwrap().replace('\\', "/");
        // A server without TLS answers PostgreSQL's SSLRequest with 'N'. Every TLS
        // mode must stop there rather than continue with a plaintext startup.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for tls in [
                "sslmode=require".to_string(),
                format!("sslmode=verify-ca sslrootcert='{ca}'"),
                "sslmode=verify-full".to_string(),
            ] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = [0u8; 8];
                    socket.read_exact(&mut request).await.unwrap();
                    socket.write_all(b"N").await.unwrap();
                    // Anything sent before the client closes the connection would
                    // be a plaintext StartupMessage.
                    let mut rest = Vec::new();
                    let _ = tokio::time::timeout(HANG_GUARD, socket.read_to_end(&mut rest))
                        .await
                        .expect("the client kept the connection open after 'N'");
                    (request, rest)
                });
                let secret = crate::interpreter::SecretValue::new(
                    "FIXTURE",
                    format!("host=127.0.0.1 port={port} user=app dbname=app password=fixture-only {tls}"),
                )
                .unwrap();
                let error = Postgres::connect(&secret, &fixture_endpoint())
                    .await
                    .err()
                    .expect("a TLS mode must not connect without TLS");
                assert_eq!(error.code, "DB_TLS", "{tls}: {error}");
                assert!(error.message.contains("No plaintext fallback"), "{error}");
                let (request, rest) = server.await.unwrap();
                // SSLRequest: length 8, request code 80877103.
                assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47], "{tls}");
                assert!(rest.is_empty(), "{tls}: client continued in plaintext: {rest:?}");
            }
        });
    }

    #[test]
    fn tls_needs_tcp_and_no_unsupported_channel_binding() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut cases = vec![
            "host=127.0.0.1 user=app dbname=app sslmode=verify-full channel_binding=require",
            "host=127.0.0.1 user=app dbname=app",
            "host=127.0.0.1 user=app dbname=app sslmode=prefer",
            "host=127.0.0.1 user=other dbname=app sslmode=verify-full",
        ];
        #[cfg(unix)]
        cases.push("host=/var/run/postgresql user=app dbname=app sslmode=verify-full");
        runtime.block_on(async {
            for case in cases {
                let secret =
                    crate::interpreter::SecretValue::new("FIXTURE", case.to_string()).unwrap();
                let error = Postgres::connect(&secret, &fixture_endpoint())
                    .await
                    .err()
                    .expect("rejected before connecting");
                assert_eq!(error.code, "DB_CONNECTION_CONFIG", "{case}: {error}");
            }
        });
    }

    #[test]
    fn capabilities_report_concurrent_index_builds_as_supported() {
        // Shipped in 0.6.1 (ntnt db reconcile); reports must not call it unimplemented.
        let capabilities = Postgres::capabilities(170_000);
        assert_eq!(
            capabilities["operations"]["concurrent_indexes"],
            "lone_named_create_index_concurrently"
        );
    }

    fn live_fixture() -> (crate::interpreter::SecretValue, Endpoint) {
        let url =
            std::env::var("NTNT_DB_TEST_ADMIN").expect("explicit disposable fixture URL required");
        let config: Config = url.parse().unwrap();
        let endpoint = Endpoint {
            connection_secret: "FIXTURE".into(),
            database: config.get_dbname().unwrap().into(),
            role: config.get_user().unwrap().into(),
        };
        let secret = crate::interpreter::SecretValue::new("FIXTURE", url).unwrap();
        (secret, endpoint)
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
    async fn live_apply_check_and_commit_get_work_limits_only_at_their_boundaries() {
        let (secret, endpoint) = live_fixture();
        // A check reads the setting through a view. The deferred trigger reads
        // it *at COMMIT*, not in an earlier statement before the ledger write.
        for (policy, seconds) in [
            (WorkPolicy::Legacy, 5),
            (WorkPolicy::Operator(None), 0),
            (WorkPolicy::Operator(Some(Duration::from_secs(12))), 12),
        ] {
            policy.scope(async {
                let schema = format!("budget_{}", uuid::Uuid::new_v4().simple());
                let pg = Postgres::connect(&secret, &endpoint).await.unwrap();
                let observer = Postgres::connect(&secret, &endpoint).await.unwrap();
                pg.begin_migration(&schema).await.unwrap();
                pg.batch(&format!("CREATE SCHEMA {schema}; CREATE TABLE {schema}.write(id int); CREATE TABLE {schema}.seen(s interval); CREATE FUNCTION {schema}.observe() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO {schema}.seen VALUES (current_setting('statement_timeout')::interval); RETURN NULL; END $$; CREATE CONSTRAINT TRIGGER at_commit AFTER INSERT ON {schema}.write DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {schema}.observe(); CREATE VIEW {schema}.check_limits AS SELECT current_setting('statement_timeout')::interval != interval '{seconds} seconds' AS wrong; INSERT INTO {schema}.write VALUES (1);")).await.unwrap();
                pg.check(&format!("SELECT NOT EXISTS (SELECT 1 FROM {schema}.check_limits WHERE wrong = true)"), &schema).await.unwrap();
                let metadata: String = pg.rows("SHOW statement_timeout", &[]).await.unwrap()[0].get(0);
                assert_eq!(metadata, "5s");
                pg.commit().await.unwrap();
                pg.begin_replay_step().await.unwrap();
                pg.batch(&format!("INSERT INTO {schema}.write VALUES (2)")).await.unwrap();
                let step = Migration { id: 1, name: "0001_write.sql".into(), checksum: String::new(), sql: String::new(), metadata: None, intent_ids: vec![], requires: Default::default(), ensures: Default::default(), sqlite_rebuild: None };
                pg.finish_replay_step(Some(&step)).await.unwrap();
                assert!(observer.rows(&format!("SELECT count(*)=2 AND bool_and(s=interval '{seconds} seconds') FROM {schema}.seen"), &[]).await.unwrap()[0].get::<_,bool>(0));
                pg.begin_migration(&schema).await.unwrap();
                pg.batch(&format!("DROP SCHEMA {schema} CASCADE; COMMIT")).await.unwrap();
            }).await;
        }
    }

    /// Live apply checks the managed catalog on both sides of every script.
    /// Count decoded definitions on that path, not elapsed time or replay work.
    #[test]
    #[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
    fn live_apply_groups_repeated_definitions_and_observes_changes() {
        use super::super::{
            adapter::Adapter,
            inventory::{CatalogDigests, Fingerprint},
        };
        let (secret, endpoint) = live_fixture();
        let schema = format!("live_{}", uuid::Uuid::new_v4().simple());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let db = Adapter::Postgres(Postgres::connect(&secret, &endpoint).await.unwrap());
                let Adapter::Postgres(pg) = &db else {
                    unreachable!()
                };
                db.begin_migration(&schema).await.unwrap();
                pg.batch(&format!("CREATE SCHEMA {schema}")).await.unwrap();
                let mut digests = CatalogDigests::default();
                let mut values = 0;
                LIVE_SHAPE_ROWS.with(|n| n.set(0));
                for i in 1..=16 {
                    pg.batch(&format!("CREATE TABLE {schema}.t{i}(id integer)"))
                        .await
                        .unwrap();
                    let full = db.catalog(&schema, &[], &[], &endpoint.role).await.unwrap();
                    let expected = Fingerprint::of(&full);
                    CATALOG_VALUES.with(|n| n.set(0));
                    let (uncovered, fp) = db
                        .fingerprint(&schema, &[], &[], &endpoint.role, &mut digests)
                        .await
                        .unwrap();
                    values += CATALOG_VALUES.with(|n| n.get());
                    assert_eq!(
                        (fp.stable, fp.stored, uncovered),
                        (expected.stable, expected.stored, full.uncovered)
                    );
                    if i == 8 || i == 16 {
                        assert_eq!(LIVE_SHAPE_ROWS.with(|n| n.get()), 2 * i, "native representatives");
                        assert_eq!(
                            values,
                            3 * i,
                            "schema, heap and column definitions for {i} prefixes"
                        );
                    }
                }
                // Between the post-script read and the next transaction, another
                // session changes existing objects. Keep the same digest cache.
                pg.batch("COMMIT").await.unwrap();
                let other = Postgres::connect(&secret, &endpoint).await.unwrap();
                other.begin_migration(&schema).await.unwrap();
                other.batch(&format!(
                    "COMMENT ON COLUMN {schema}.t2.id IS 'different'; COMMENT ON TABLE {schema}.t3 IS 'different'; ALTER TABLE {schema}.t1 ADD CHECK (id BETWEEN 1 AND 4 AND id <> 2)"
                ))
                .await
                .unwrap();
                other.batch("COMMIT").await.unwrap();
                db.begin_migration(&schema).await.unwrap();
                let full = db.catalog(&schema, &[], &[], &endpoint.role).await.unwrap();
                let expected = Fingerprint::of(&full);
                // This expression has distinct stored and restore-stable forms (#460).
                assert!(expected.stored.is_some());
                let (uncovered, fp) = db
                    .fingerprint(&schema, &[], &[], &endpoint.role, &mut digests)
                    .await
                    .unwrap();
                assert_eq!(
                    (fp.stable, fp.stored, uncovered),
                    (expected.stable, expected.stored, full.uncovered)
                );
                pg.batch(&format!("DROP SCHEMA {schema} CASCADE; COMMIT")).await.unwrap();
            });
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
    async fn live_apply_shape_cutoff_preserves_the_full_fingerprint() {
        use super::super::inventory::{CatalogDigests, Fingerprint};
        let (secret, endpoint) = live_fixture();
        let pg = Postgres::connect(&secret, &endpoint).await.unwrap();
        let schema = format!("cutoff_{}", uuid::Uuid::new_v4().simple());
        pg.begin_migration(&schema).await.unwrap();
        // Cross-schema inheritance supplies one uncovered relation. Each column comment
        // and table comment below creates a distinct shape in its respective reader.
        pg.batch(&format!("CREATE SCHEMA {schema}; CREATE SCHEMA {schema}_ext; CREATE TABLE {schema}_ext.parent(id integer); CREATE TABLE {schema}.v () INHERITS ({schema}_ext.parent)"))
            .await.unwrap();
        let mut digests = CatalogDigests::default();
        for i in 1..=65 {
            pg.batch(&format!("CREATE TABLE {schema}.t{i}(id integer); COMMENT ON TABLE {schema}.t{i} IS 'table {i}'; COMMENT ON COLUMN {schema}.t{i}.id IS 'column {i}'"))
                .await.unwrap();
            if i == 1 {
                pg.batch(&format!(
                    "ALTER TABLE {schema}.t1 ADD CHECK (id BETWEEN 1 AND 4 AND id <> 2)"
                ))
                .await
                .unwrap();
            }
            let shapes = i + 1; // tables plus the inheriting child
            if shapes < 64 {
                continue;
            }
            let full = pg.catalog(&schema, &[], &[], &endpoint.role).await.unwrap();
            let expected = Fingerprint::of(&full);
            assert!(expected.stored.is_some());
            assert!(full.uncovered.iter().any(|key| key == "relation:v"));
            LIVE_SHAPE_ROWS.with(|n| n.set(0));
            let (uncovered, fp) = pg
                .live_fingerprint(&schema, &[], &[], &endpoint.role, &mut digests)
                .await
                .unwrap();
            assert_eq!(
                (uncovered, fp.stable, fp.stored),
                (full.uncovered, expected.stable, expected.stored),
                "{shapes} shapes"
            );
            // At 64 both readers use representatives. At 65 both fall back;
            // at 66 taking the limited sample as complete would lose keys.
            assert_eq!(
                LIVE_SHAPE_ROWS.with(|n| n.get()),
                if shapes == 64 { 2 * shapes } else { 0 },
                "{shapes} shapes"
            );
        }
        pg.rollback().await.unwrap();
    }

    /// Scratch must fingerprint all keys, but not decode and canonicalize an
    /// identical native definition once per table at every prefix (#421).
    #[test]
    #[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
    fn repeated_table_shapes_inspect_linearly_many_catalog_values() {
        use super::super::inventory::CatalogDigests;
        let url =
            std::env::var("NTNT_DB_TEST_ADMIN").expect("explicit disposable fixture URL required");
        let config: Config = url.parse().unwrap();
        let endpoint = Endpoint {
            connection_secret: "FIXTURE".into(),
            database: config.get_dbname().unwrap().into(),
            role: config.get_user().unwrap().into(),
        };
        let secret = crate::interpreter::SecretValue::new("FIXTURE", url).unwrap();
        let schema = format!("replay_{}", uuid::Uuid::new_v4().simple());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let pg = Postgres::connect(&secret, &endpoint).await.unwrap();
                pg.begin_replay_step().await.unwrap();
                pg.batch(&format!("CREATE SCHEMA {schema}")).await.unwrap();
                let mut digests = CatalogDigests::default();
                let mut values = 0;
                for i in 1..=16 {
                    pg.batch(&format!("CREATE TABLE {schema}.t{i}(id integer)"))
                        .await
                        .unwrap();
                    let expected = pg.catalog(&schema, &[], &[], &endpoint.role).await.unwrap();
                    CATALOG_VALUES.with(|n| n.set(0));
                    let (uncovered, fp) = pg
                        .replay_catalog_state(&schema, &[], &[], &endpoint.role, Some(&mut digests))
                        .await
                        .unwrap();
                    values += CATALOG_VALUES.with(|n| n.get());
                    assert_eq!(fp.unwrap(), super::super::inventory::json_digest(&expected));
                    assert_eq!(uncovered, expected.uncovered);
                    if i == 8 || i == 16 {
                        // The schema, a table shape, and a column shape per state.
                        assert_eq!(values, 3 * i, "definitions inspected for {i} prefixes");
                    }
                }
                pg.rollback().await.unwrap();
            });
    }

    #[test]
    #[ignore = "requires disposable PostgreSQL; mandatory CI db catalog lane"]
    fn target_transaction_is_really_read_only_even_for_superuser() {
        let url =
            std::env::var("NTNT_DB_TEST_ADMIN").expect("explicit disposable fixture URL required");
        let config: Config = url.parse().unwrap();
        let endpoint = Endpoint {
            connection_secret: "FIXTURE".into(),
            database: config.get_dbname().unwrap().into(),
            role: config.get_user().unwrap().into(),
        };
        let secret = crate::interpreter::SecretValue::new("FIXTURE", url).unwrap();
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let pg=Postgres::connect(&secret,&endpoint).await.unwrap();
            pg.begin_readonly().await.unwrap();
            let r=pg.rows("SELECT current_setting('transaction_read_only'),current_setting('transaction_isolation')",&[]).await.unwrap();
            assert_eq!(r[0].get::<_,String>(0),"on");
            assert_eq!(r[0].get::<_,String>(1),"repeatable read");
            let failure=pg.batch("CREATE TABLE public.ntnt245_readonly_canary(id integer)").await.unwrap_err();
            assert!(failure.message.contains("25006"),"{failure}");
            pg.rollback().await.unwrap();
            let exists=pg.rows("SELECT to_regclass('public.ntnt245_readonly_canary') IS NOT NULL",&[]).await.unwrap();
            assert!(!exists[0].get::<_,bool>(0));
        });
    }
}
