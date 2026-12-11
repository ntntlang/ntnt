//! Exact-plan relational execution. No plan digest self-authorizes a write.
//! The caller retains progress across cancellation; sessions are never pooled.
use super::adapter::{self, Access, Adapter, Identity};
use super::adoption::{self, Adoption};
use super::inventory::{json_digest, CapturedInputs, CatalogDigests, Fingerprint};
use super::model::{Catalog, History};
use super::{operator, plan_state};
use super::{Diagnostic, Result};
use serde_json::{json, Value};

fn stale() -> Diagnostic {
    Diagnostic::new("DB_PLAN_STALE", "Execution artifact is incomplete or no longer matches captured inputs, policy, target, history or catalog. Review a new plan; do not blindly retry SQL.")
}

/// Whether the observed target identity is the one a plan bound, for
/// `reconcile`. Plans saved by ntnt 0.6.1 bind no `transport`: that release
/// connected only with sslmode=disable. Such a binding matches a plaintext
/// session whose identity is otherwise equal, so an attempt 0.6.1 left behind
/// can be resolved after upgrading, while `plan` refuses to run until it is.
/// `locked_prefix` (migrate) still compares exactly: it needs a new plan.
fn reconcile_target_matches(observed: &Value, bound: &Value) -> bool {
    if observed == bound {
        return true;
    }
    let (Some(observed), Some(bound)) = (observed.as_object(), bound.as_object()) else {
        return false;
    };
    let plaintext = observed
        .get("transport")
        .and_then(|transport| transport["sslmode"].as_str())
        == Some("disable");
    if bound.contains_key("transport") || !plaintext {
        return false;
    }
    let mut observed = observed.clone();
    observed.remove("transport");
    observed == *bound
}

/// Validate the descriptor, ordered prefix evidence and exact captured source.
/// This is pure: no I/O or approval lookup. Old inspection-only artifacts fail closed.
pub(super) fn validate(inputs: &CapturedInputs, saved: &Value) -> Result<usize> {
    validate_named(inputs, saved, plan_state::Files::default())
}

/// `validate`, naming the user's `files` in a refusal. An artifact that is not
/// an intact saved plan is refused as invalid; then a plan for another
/// database or target, under another policy or with changed inputs is
/// refused naming what changed (#423). Each of those checks is also one of
/// the conditions below, so the same plans are accepted and refused.
pub(super) fn validate_named(
    inputs: &CapturedInputs,
    saved: &Value,
    files: plan_state::Files,
) -> Result<usize> {
    validate_descriptor(inputs, saved, files, false)
}

fn validate_descriptor(
    inputs: &CapturedInputs,
    saved: &Value,
    files: plan_state::Files,
    settle_attempt: bool,
) -> Result<usize> {
    plan_state::intact(saved)?;
    plan_state::selection(inputs, saved, files)?;
    plan_state::policy(inputs, saved, files)?;
    plan_state::inputs(inputs, saved, files)?;
    let plan = &saved["plan"];
    let action = Adoption::from_plan(inputs, saved).map_err(|_| stale())?;
    let end = action.as_ref().map_or(inputs.migrations.len(), |a| a.count);
    let b = &plan["binding"];
    let base = b["applied_count"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(stale)?;
    let reference = action.as_ref().map_or(base, |a| a.count);
    let fingerprints = plan["execution"]["prefix_fingerprints"]
        .as_array()
        .ok_or_else(stale)?;
    // intact() validated a contiguous run of digests after any leading
    // nulls. Missing positions are legal only for a baseline, never as
    // evidence to execute or resume a migration. Older dense plans work too.
    let checkpoint = fingerprints.iter().take_while(|v| v.is_null()).count();
    if checkpoint != 0 {
        let matches = match &action {
            Some(a) => a.kind == "adopt_baseline" && a.count == checkpoint,
            None => plan_state::adopted_ledger(inputs, checkpoint, base)
                .is_some_and(|history| json_digest(&history) == b["base_history_digest"]),
        };
        if !matches {
            return Err(stale());
        }
    }
    let pre_native = plan["execution"].get("replay").is_none();
    let pending = |pre_scope: bool| {
        let start = if action.is_some() {
            inputs.migrations.len()
        } else {
            base
        };
        Value::Array(
            inputs
                .migrations
                .iter()
                .skip(start)
                .map(|m| {
                    let mut descriptor = m.summary();
                    descriptor["analysis"] = json!(if pre_scope {
                        super::analysis::pre_scope_descriptor(&m.sql, &inputs.config.schema)
                    } else {
                        super::analysis::analyze_descriptor(
                            &inputs.config.engine,
                            &m.sql,
                            &inputs.config.schema,
                            &inputs.history_schemas,
                            pre_native,
                        )
                    });
                    descriptor
                })
                .collect(),
        )
    };
    // Compare the *whole* historical descriptor. Never trust an artifact's
    // version claim or mix and match its old and current migration summaries.
    let pre_scope_eligible = settle_attempt
        && inputs.config.engine == "postgresql"
        && action.is_none()
        && pre_native
        && b["canonicalization_version"] == 1
        && plan["execution"].get("outside_objects").is_none()
        && plan["pending"].as_array().is_some_and(|ms| {
            ms.iter()
                .any(|m| m["analysis"]["non_transactional"] == true)
        });
    if saved["format_version"] != 1
        || saved["outcome"] != "pass"
        || saved["plan_digest"] != json_digest(plan)
        || plan["authorized"] != false
        || plan["executable"] != false
        || plan["classification"] != "requires_review"
        || plan["candidate"]["outcome"] != "pass"
        || plan["execution"]["format"]
            != if action.is_some() {
                adoption::format(&inputs.config.engine)
            } else if plan["execution"].get("outside_replacements").is_some() {
                super::replacement::FORMAT
            } else {
                adapter::execution_format(&inputs.config.engine)
            }
        || base > inputs.migrations.len()
        || action.as_ref().is_some_and(|a| base != a.base_count())
        || fingerprints.len() != end + 1
        || plan["candidate"]["fingerprint"] != fingerprints[end]
        || b["expected_base_digest"] != fingerprints[reference]
        || b["base_catalog_digest"] != fingerprints[reference]
        || b["format_version"] != 1
        || !b["base_history_digest"].as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
        || b["adapter"] != adapter::catalog_format(&inputs.config.engine)
        || !plan_state::canonicalization_known(b)
        || b["input_digest"] != inputs.input_digest
        || b["policy_digest"] != inputs.policy_digest
        || b["database"] != inputs.database_name
        || b["target_name"] != inputs.target_name
        || b["managed_schema"] != inputs.config.schema
        || !limits_match(inputs, plan)
        || outside_objects(saved).is_err()
        || super::replacement::descriptor(inputs, saved, base).is_err()
        || (plan["pending"] != pending(false)
            && !(pre_scope_eligible && plan["pending"] == pending(true)))
        || inputs.migrations.iter().take(end).any(|m| {
            !super::analysis::analyze_for(&inputs.config.engine, &m.sql, &inputs.config.schema)
                .replay_supported
        })
    {
        return Err(stale());
    }
    Ok(base)
}

/// The objects outside the managed scope a plan inspects on the target, by
/// catalog key: everything its replay found the history creates there
/// (`report::Replayed::outside`). A plan without the field inspects none:
/// its history creates nothing there, or it was saved before plans recorded
/// them and inspected none either.
pub(super) fn outside_objects(saved: &Value) -> Result<Vec<String>> {
    let Some(list) = saved["plan"]["execution"].get("outside_objects") else {
        return Ok(vec![]);
    };
    let keys: Option<Vec<String>> =
        list.as_array()
            .filter(|keys| !keys.is_empty())
            .and_then(|keys| {
                keys.iter()
                    .map(|key| {
                        key.as_str()
                            .filter(|key| !key.is_empty())
                            .map(str::to_owned)
                    })
                    .collect()
            });
    match keys {
        Some(keys) if keys.windows(2).all(|pair| pair[0] < pair[1]) => Ok(keys),
        _ => Err(stale()),
    }
}

/// A plan binds the effective limits. One saved before plans recorded them
/// implies the defaults, so it stays valid while no limits table is declared.
fn limits_match(inputs: &CapturedInputs, plan: &Value) -> bool {
    match plan["execution"].get("limits") {
        Some(saved) => {
            super::WorkPolicy::for_descriptor(inputs, plan)
                .descriptor(inputs)
                .as_ref()
                == Some(saved)
        }
        None => inputs.config.limits.is_none(),
    }
}

/// Whether a POSIX shell takes `name` as a variable name,
/// `[A-Za-z_][A-Za-z0-9_]*`. `export` refuses the `.` and `-` that a secret
/// name may hold (CodeRabbit 4656381389).
fn shell_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Resolve exact approval through the existing secret provider. The protected
/// provider and DB owner are trusted boundaries, not adversaries this can sandbox.
/// A refusal names the database and its approval secret, never the secret's
/// value, and says how to approve this plan (#425). `command` (`migrate` or
/// `reconcile`) with `rerun`, its flags as shell words, runs this plan again.
fn authorize(inputs: &CapturedInputs, saved: &Value, command: &str, rerun: &str) -> Result<()> {
    use crate::stdlib::secrets::ManifestSecretError::*;
    let database = &inputs.database_name;
    let refuse = |message: String, next_action: String| {
        let mut d = Diagnostic::new("DB_APPROVAL_REQUIRED", &message);
        d.next_action = next_action;
        d
    };
    let Some(name) = inputs.config.approval_secret.as_ref() else {
        let suggested = format!(
            "{}_MIGRATION_APPROVAL",
            database.to_ascii_uppercase().replace('-', "_")
        );
        return Err(refuse(
            format!("Database {database} declares no approval_secret, so migrate cannot run any plan for it. No target or ledger writes were attempted."),
            format!("Declare one: add approval_secret = \"{suggested}\" to [databases.{database}] and a {} table to the manifest. The manifest is part of the plan, so then plan, review and approve again: set {suggested} to the new plan's plan_digest through the secrets provider and run migrate with that plan.", super::secrets_table(&suggested)),
        ));
    };
    // The digest of an intact saved plan: validate ran first.
    let digest = saved["plan_digest"].as_str().unwrap_or_default();
    match crate::stdlib::secrets::require_from_manifest(name, &inputs.document) {
        Ok(approval) if saved["plan_digest"].as_str() == Some(approval.expose()) => Ok(()),
        Err(Undeclared) => Err(refuse(
            format!("Approval secret {name} is not declared under [secrets] in the manifest, so database {database}'s approval_secret cannot be resolved. No target or ledger writes were attempted."),
            format!("Add a {} table to the manifest (the name only, never its value). The manifest is part of the plan, so then plan, review and approve again: set {name} to the new plan's plan_digest through the secrets provider and run migrate with that plan.", super::secrets_table(name)),
        )),
        // Unset, or a value that is not this plan's digest: say how to
        // approve this plan. A name a shell cannot export is passed with
        // `env`; neither the name nor the hex digest holds a quote.
        Ok(_) | Err(UnsetInEnvironment | UnsetInProvider) => Err(refuse(
            format!("Approval secret {name} (database {database}'s approval_secret) does not hold this plan's plan_digest; migrate runs a plan only when it does. No target or ledger writes were attempted; provider details suppressed."),
            if shell_variable_name(name) {
                format!("Set {name} to this plan's plan_digest, {digest}, through the secrets provider (for local development with the env provider: export {name}={digest}), then rerun {command} with the same plan.")
            } else {
                format!("Set {name} to this plan's plan_digest, {digest}, through the secrets provider, then rerun {command} with the same plan. For local development with the env provider, run `env '{name}={digest}' ntnt db {command}{rerun}`: a shell cannot export {name}, which is not a shell variable name.")
            },
        )),
        // The secret could not be read, so setting it again would not help:
        // say why, as for a connection secret (the provider's configuration,
        // availability or access, or a value that is not Unicode).
        Err(error) => {
            let mut d = super::report::unresolved_secret("approval", name, &inputs.config.engine, error);
            d.code = "DB_APPROVAL_REQUIRED".into();
            d.message.push_str(" No target or ledger writes were attempted.");
            Err(d)
        }
    }
}

/// Validate a fresh snapshot under session ownership and native relation locks.
/// Matching progress is recognized at *every* planned prefix, never by final
/// catalog alone. An unrelated extension, dirty history or changed SQL blocks it.
/// The next pending migration, if it is a lone CREATE INDEX CONCURRENTLY.
fn pending_concurrent_index(
    inputs: &CapturedInputs,
    applied: usize,
) -> Option<super::analysis::ConcurrentIndex> {
    if inputs.config.engine != "postgresql" {
        return None;
    }
    let migration = inputs.migrations.get(applied)?;
    super::analysis::concurrent_index(&migration.sql, &inputs.config.schema)
}

/// Validation result: applied count, history, identity, adoption already recorded.
type Prefix = (usize, History, Identity, bool);

/// `base` is `validate(inputs, saved)`. The plan and captured inputs never
/// change during a run, so callers validate once, not for every migration.
/// `digests` fingerprints the target catalog, reusing unchanged objects.
async fn locked_prefix(
    db: &Adapter,
    inputs: &CapturedInputs,
    saved: &Value,
    base: usize,
    digests: &mut CatalogDigests,
) -> Result<Prefix> {
    let action = Adoption::from_plan(inputs, saved)?;
    db.begin_migration(&inputs.config.schema).await?;
    let identity = db.identity(&inputs.endpoint).await?;
    let planned = &saved["plan"]["binding"]["target"];
    if json!(&identity) != *planned {
        return Err(plan_state::target(
            planned,
            &json!(&identity),
            &inputs.config.engine,
        ));
    }
    let history = if action.is_some() {
        let history = db.history().await?;
        if history.scope.is_some() {
            db.writable_history(&inputs.database_name, &inputs.config.schema)
                .await?
        } else {
            history
        }
    } else {
        db.writable_history(&inputs.database_name, &inputs.config.schema)
            .await?
    };
    let applied = super::report::prefix(&history, inputs)?;
    let outside = outside_objects(saved)?;
    let (uncovered, fingerprint) = db
        .fingerprint(
            &inputs.config.schema,
            &inputs.history_schemas,
            &outside,
            &inputs.endpoint.role,
            digests,
        )
        .await?;
    let fingerprints = &saved["plan"]["execution"]["prefix_fingerprints"];
    let base_history = &saved["plan"]["binding"]["base_history_digest"];
    let adopted = if let Some(action) = &action {
        if !uncovered.is_empty() || !fingerprint.matches(&fingerprints[action.count]) {
            return Err(plan_state::catalog(inputs, action.count, &uncovered));
        }
        if history == action.after(inputs)? {
            true
        } else {
            action.before(inputs, &history)?;
            if json_digest(&history) != *base_history {
                return Err(plan_state::history(inputs, action.base_count(), applied));
            }
            false
        }
    } else {
        // Name the binding that changed (#423). An index nobody recorded an
        // attempt for is drift, not progress.
        if applied < base || (applied == base && json_digest(&history) != *base_history) {
            return Err(plan_state::history(inputs, base, applied));
        }
        if !uncovered.is_empty() || !fingerprint.matches(&fingerprints[applied]) {
            return Err(plan_state::catalog(inputs, applied, &uncovered));
        }
        false
    };
    db.validate_execution_scope(&inputs.config.schema, &inputs.history_schemas, &outside)
        .await?;
    Ok((applied, history, identity, adopted))
}

fn mark_counts(report: &mut Value, history: &History) {
    for (key, value) in history.counts().as_object().unwrap() {
        report[key] = value.clone();
    }
}
fn mark_prefix(report: &mut Value, count: usize, history: &History) {
    let counts = history.counts();
    let adopted = counts["adopted_count"].as_u64().unwrap_or(0);
    let imported = counts["imported_count"].as_u64().unwrap_or(0);
    for (index, entry) in report["progress"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .take(count)
        .enumerate()
    {
        if entry["state"] != "committed" {
            entry["state"] = json!(if (index as u64) < adopted {
                "baseline_covered"
            } else if (index as u64) < imported {
                "history_imported"
            } else {
                "already_applied"
            });
        }
    }
    mark_counts(report, history);
}

/// Reconnect after an uncertain COMMIT, reacquire ownership and inspect *without*
/// replaying any SQL. Failure leaves the uncertain item unknown and preserves all
/// earlier acknowledged commits. A later invocation may repeat this inspection.
async fn reconcile(
    inputs: &CapturedInputs,
    saved: &Value,
    report: &mut Value,
    attempted: Option<usize>,
) -> Result<()> {
    operator::event("reconcile_prefix", None, None);
    let base = validate(inputs, saved)?;
    let db = connect(inputs, saved).await?;
    db.own_migrations(inputs.limits().migrator_wait()).await?;
    let (count, history, identity, adopted) =
        locked_prefix(&db, inputs, saved, base, &mut CatalogDigests::default()).await?;
    db.rollback().await?;
    report["target"]["identity"] = identity.report_value();
    if Adoption::from_plan(inputs, saved)?.is_some() {
        mark_counts(report, &history);
        if attempted.is_some() || adopted {
            report["progress"][0]["state"] = json!(if adopted { "committed" } else { "failed" });
        }
        report["progress"][0]["reconciled"] = json!(true);
        report["reconciliation"] = history.counts();
        report["reconciliation"]["outcome"] = json!("pass");
        return Ok(());
    }
    if attempted.is_some_and(|attempted| count < attempted) || count > inputs.migrations.len() {
        return Err(stale());
    }
    mark_prefix(report, count, &history);
    if let Some(attempted) = attempted {
        report["progress"][attempted]["state"] = json!(if count > attempted {
            "committed"
        } else {
            "failed"
        });
        report["progress"][attempted]["reconciled"] = json!(true);
    }
    report["reconciliation"] = history.counts();
    report["reconciliation"]["outcome"] = json!("pass");
    Ok(())
}

async fn connect(inputs: &CapturedInputs, saved: &Value) -> Result<Adapter> {
    let name = &inputs.endpoint.connection_secret;
    let secret =
        crate::stdlib::secrets::require_from_manifest(name, &inputs.document).map_err(|error| {
            super::report::unresolved_secret("target", name, &inputs.config.engine, error)
        })?;
    connect_target(inputs, saved, &secret).await
}

/// Open the plan-bound session after resolving the selected deployment secret.
pub(super) async fn connect_target(
    inputs: &CapturedInputs,
    saved: &Value,
    secret: &crate::interpreter::SecretValue,
) -> Result<Adapter> {
    Adapter::connect(
        secret,
        &inputs.endpoint,
        &inputs.config.engine,
        Access::Execute {
            target: saved["plan"]["binding"]["target"].clone(),
            statement_limit: inputs.limits().statement(),
        },
        inputs.config.declared_extensions(),
    )
    .await
}

/// Count only checks actually attempted on this target in this invocation.
/// Historical transition checks never become permanent verify assertions.
async fn checks(
    db: &Adapter,
    checks: &std::collections::BTreeMap<String, String>,
    inputs: &CapturedInputs,
    outside: &[String],
    source: &str,
    phase: &str,
    report: &mut Value,
) -> Result<()> {
    if checks.is_empty() {
        return Ok(());
    }
    let schema = inputs.config.schema.as_str();
    let mut tables: Vec<_> = checks
        .values()
        .flat_map(|sql| super::analysis::check_tables(sql, schema))
        .collect();
    tables.sort();
    tables.dedup();
    operator::event("check_locks", Some(source), None);
    db.lock_for_checks(&tables).await?;
    db.check_purity(schema, &inputs.history_schemas, outside)
        .await?;
    // Before any check of this phase runs, refuse one that would compare a
    // column with another operator than the application's, or read a view
    // that writes or takes locks (#456).
    for (name, sql) in checks {
        let hazards = db.check_hazards(schema, sql).await?;
        if !hazards.is_empty() {
            let mut d = super::check_hazard_refusal(name, phase, &hazards);
            d.source = Some(source.into());
            return Err(d);
        }
    }
    for (name, sql) in checks {
        report["assertions"]["outcome"] = json!("unknown");
        // Checks read with row_security=off. Where row-level security
        // applies to the migration role, PostgreSQL refuses the read with a
        // bare SQLSTATE 42501. A check that names such a table is refused by
        // name before it runs. One that may reach such a table through a
        // view runs, and its SQLSTATE 42501 is explained the same way.
        let read: Vec<String> = super::analysis::check_tables(sql, schema)
            .into_iter()
            .filter(|(s, _)| s == schema)
            .map(|(_, table)| table)
            .collect();
        let role = &inputs.endpoint.role;
        let result = match db.row_security_blocked(schema, &read).await {
            Ok(blocked) if blocked.iter().any(|r| r.direct) => Err(super::row_security_refusal(
                name, phase, role, &blocked, false,
            )),
            Ok(blocked) => {
                // Only checks that actually run count as executed.
                let count = report["assertions"]["executed"].as_u64().unwrap_or(0);
                report["assertions"]["executed"] = json!(count + 1);
                // Only PostgreSQL's row-security refusal is explained so: a
                // view may name a table it does not read, and another
                // SQLSTATE 42501 (a missing SELECT privilege) stays the
                // server's (#457 review).
                operator::event("check", Some(source), None);
                db.check(sql, schema).await.map_err(|d| {
                    if !blocked.is_empty() && d.code == "DB_CHECK_ROW_SECURITY" {
                        super::row_security_refusal(name, phase, role, &blocked, true)
                    } else {
                        d
                    }
                })
            }
            Err(d) => Err(d),
        };
        if report["assertions"]["checks"].is_null() {
            report["assertions"]["checks"] = json!([]);
        }
        report["assertions"]["checks"].as_array_mut().unwrap().push(json!({"source":source,"name":name,"phase":phase,"outcome":if result.is_ok() {"pass"} else {"fail"}}));
        report["assertions"]["outcome"] = json!(if result.is_ok() { "pass" } else { "fail" });
        result.map_err(|mut d| {
            d.source = Some(source.into());
            d
        })?;
    }
    Ok(())
}

/// Report the runtime policy under the vocabulary of the approved plan.
fn report_limits(inputs: &CapturedInputs, report: &mut Value) {
    match super::WorkPolicy::current() {
        super::WorkPolicy::Legacy if inputs.plan_limits().is_some() => {
            report["limits"] = inputs.limits().report()
        }
        policy @ super::WorkPolicy::Operator(_) => {
            report["limits"] = policy
                .descriptor(inputs)
                .expect("operator policy always binds a descriptor")
        }
        _ => (),
    }
}

/// Reserve part of the CLI's outer deadline for fresh reconciliation. Dropping
/// the timed-out future drops its owned physical connection before recovery starts.
async fn work_deadline<T>(
    future: impl std::future::Future<Output = Result<T>>,
    budget: std::time::Duration,
) -> Result<T> {
    if super::WorkPolicy::current().outer(budget).is_none() {
        return future.await;
    }
    tokio::time::timeout(budget, future).await.map_err(|_| {
        Diagnostic::new(
            "DB_TIMEOUT",
            "Migration work deadline exceeded; session discarded and committed progress retained.",
        )
    })?
}

fn uncertain_commit(report: &Value) -> Option<usize> {
    report["progress"]
        .as_array()?
        .iter()
        .position(|entry| entry["state"] == "unknown" && entry["phase"] == "commit")
}

/// Can this artifact start pending work? Inspection with `--against` and
/// migration agree; reconciling an existing attempt does not start work.
pub(super) fn validate_replay_evidence(saved: &Value) -> Result<()> {
    if saved["plan"]["execution"]["replay"] != "native-isolated-v1"
        && saved["plan"]["pending"].as_array().is_some_and(|ms| {
            ms.iter()
                .any(|m| m["analysis"]["non_transactional"] == true)
        })
    {
        let mut d = Diagnostic::new(
            "DB_PLAN_STALE",
            "This plan has no native replay evidence for its pending non-transactional migration.",
        );
        d.next_action = "Generate a fresh plan on a private replay instance, review it and approve its new digest.".into();
        return Err(d);
    }
    Ok(())
}

/// Execute one immutable transition per transaction. No bootstrap precedes
/// authorization and locked revalidation. Any failure discards the physical
/// session; an uncertain commit only triggers fresh inspection, never SQL retry.
pub(super) async fn migrate(
    inputs: &CapturedInputs,
    saved: &Value,
    rerun: &str,
    report: &mut Value,
) -> Result<()> {
    validate(inputs, saved)?;
    validate_replay_evidence(saved)?;
    let action = Adoption::from_plan(inputs, saved)?;
    authorize(inputs, saved, "migrate", rerun)?;
    report["database"] = json!(inputs.database_name);
    report["target"] = json!({"name":inputs.target_name,"schema":inputs.config.schema});
    report["plan_digest"] = saved["plan_digest"].clone();
    report["source"] =
        json!({"input_digest":inputs.input_digest,"policy_digest":inputs.policy_digest});
    report_limits(inputs, report);
    report["progress"] = json!(inputs
        .migrations
        .iter()
        .map(|m| json!({"source":m.name,"state":"not_run"}))
        .collect::<Vec<_>>());
    if let Some(action) = &action {
        report["progress"] = json!([{"kind":action.kind,"through_id":action.through_id,"covered_count":action.count,"state":"not_run","migration_sql_executed":false}]);
    }
    let result = work_deadline(
        apply_owned(inputs, saved, report),
        inputs.limits().work_deadline(),
    )
    .await;
    let interrupted = result.as_ref().is_err_and(|d| d.code == "DB_CANCELLED");
    let uncertain = uncertain_commit(report);
    if interrupted || (result.is_err() && uncertain.is_some()) {
        let attempted = if interrupted {
            report["progress"]
                .as_array()
                .and_then(|steps| steps.iter().position(|e| e["state"] == "unknown"))
        } else {
            uncertain
        };
        // The old connection is gone. Only the bound target, under freshly
        // acquired ownership, can establish which atomic prefixes are durable.
        let reserve = inputs.limits().total_deadline() - inputs.limits().work_deadline();
        let recovery = operator::cleanup(reconcile(inputs, saved, report, attempted));
        if let Err(d) = tokio::time::timeout(reserve, recovery)
            .await
            .unwrap_or_else(|_| {
                Err(Diagnostic::new(
                    "DB_TIMEOUT",
                    "Fresh inspection did not finish within the reconciliation reserve.",
                ))
            })
        {
            report["reconciliation"] = json!({"outcome":"unknown","diagnostic":d});
        }
    }
    result
}

/// Own the connection inside the cancellable work future, never outside it.
/// Attempts per migration when a lock is not granted within lock_timeout (or
/// this session is a deadlock victim). Each attempt rolls back completely.
const LOCK_ATTEMPTS: u32 = 4;

/// Backoff before a lock retry: 250 ms doubling, plus up to 100 ms of jitter
/// so competing sessions do not retry in lockstep.
fn lock_backoff(attempt: u32) -> std::time::Duration {
    let jitter = rand::random::<u64>() % 100;
    std::time::Duration::from_millis((250u64 << attempt.min(4)) + jitter)
}

async fn apply_owned(inputs: &CapturedInputs, saved: &Value, report: &mut Value) -> Result<()> {
    let db = operator::interruptible(connect(inputs, saved)).await?;
    let result = operator::interruptible(apply_transactions(&db, inputs, saved, report)).await;
    if result.as_ref().is_err_and(|d| d.code == "DB_CANCELLED") {
        let rolled_back = cancel_and_rollback(&db).await;
        // A successful ROLLBACK can be a no-op after a raced COMMIT.
        report["cleanup"] = json!(if rolled_back.is_ok() {
            "pass"
        } else {
            "unknown"
        });
    }
    result
}

async fn cancel_and_rollback(db: &Adapter) -> Result<()> {
    db.cancel_running().await;
    operator::event("rollback", None, None);
    let rolled_back = operator::cleanup(db.rollback()).await;
    if rolled_back.is_err() {
        // The first cancel could have arrived before dispatch of the query.
        db.cancel_running().await;
    }
    rolled_back
}

async fn apply_transactions(
    db: &Adapter,
    inputs: &CapturedInputs,
    saved: &Value,
    report: &mut Value,
) -> Result<()> {
    let action = Adoption::from_plan(inputs, saved)?;
    let base = validate(inputs, saved)?;
    let replacements = super::replacement::descriptor(inputs, saved, base)?;
    let outside = outside_objects(saved)?;
    operator::event("acquire_ownership", None, None);
    db.own_migrations(inputs.limits().migrator_wait()).await?;
    let mut digests = CatalogDigests::default();
    // Old plans may predate SQLite's schema date guard. Inspect the entire
    // still-pending suffix *before* its first write, not the plan's original
    // base: a matching committed prefix may itself need a forward repair.
    let mut dates_checked_from = inputs.migrations.len();
    let mut check_future_replacements = !replacements.is_empty();
    let mut lock_retries = 0u32;
    loop {
        operator::event("validate_prefix", None, None);
        let assertions_before = report["assertions"].clone();
        let (applied, history, identity, adopted) =
            match locked_prefix(db, inputs, saved, base, &mut digests).await {
                Err(d) if d.code == "DB_LOCK_CONFLICT" && lock_retries + 1 < LOCK_ATTEMPTS => {
                    operator::event("lock_conflict_retry", None, None);
                    db.rollback().await?;
                    tokio::time::sleep(lock_backoff(lock_retries)).await;
                    lock_retries += 1;
                    continue;
                }
                other => other?,
            };
        report["capabilities"] = identity.capabilities();
        report["target"]["identity"] = identity.report_value();
        if action.is_some() {
            mark_counts(report, &history);
            if adopted {
                db.rollback().await?;
                report["progress"][0]["state"] = json!(if action
                    .as_ref()
                    .is_some_and(|a| a.kind == "import_legacy_v1")
                {
                    "already_imported"
                } else {
                    "already_adopted"
                });
                report["outcome"] = json!("pass");
                return Ok(());
            }
        } else {
            mark_prefix(report, applied, &history);
            if check_future_replacements {
                // Don't commit an earlier step of an already stale approval.
                // The immediately pending replacement is checked under its lock.
                for e in replacements.iter().filter(|e| e.position > applied + 1) {
                    super::replacement::check_before(db, inputs, e, None).await?;
                }
                check_future_replacements = false;
            }
            if inputs.config.engine == "sqlite" && applied < dates_checked_from {
                for m in &inputs.migrations[applied..dates_checked_from] {
                    if let Err(d) = super::sqlite_sql::dates::validate(m) {
                        db.rollback().await?;
                        return Err(d);
                    }
                }
                dates_checked_from = applied;
            }
            if applied == inputs.migrations.len() {
                db.rollback().await?;
                report["outcome"] = json!("pass");
                return Ok(());
            }
        }
        let progress_index = if action.is_some() { 0 } else { applied };
        let source = if action.is_none() {
            Some(inputs.migrations[applied].name.as_str())
        } else {
            None
        };
        let reference = action.as_ref().map_or(applied + 1, |a| a.count);
        let concurrent = if action.is_some() {
            None
        } else {
            pending_concurrent_index(inputs, applied)
        };
        if let Some(index) = &concurrent {
            build_concurrent(db, inputs, saved, report, applied, &history, index).await?;
            report["progress"][progress_index]["lock_retries"] = json!(lock_retries);
            lock_retries = 0;
            report["covered_count"] = json!(applied + 1);
            report["applied_count"] =
                json!(history.counts()["applied_count"].as_u64().unwrap() + 1);
            if applied + 1 == inputs.migrations.len() {
                report["outcome"] = json!("pass");
                return Ok(());
            }
            continue;
        }
        report["progress"][progress_index]["state"] = json!("unknown");
        let mut locks = None;
        let work = async {
            if action.is_some() {
                checks(
                    db,
                    &inputs.config.adoption_checks,
                    inputs,
                    &outside,
                    "manifest",
                    "adoption",
                    report,
                )
                .await?;
            } else {
                let migration = &inputs.migrations[applied];
                checks(
                    db,
                    &migration.requires,
                    inputs,
                    &outside,
                    &migration.name,
                    "requires",
                    report,
                )
                .await?;
                // READ COMMITTED rechecks this specific input after obtaining
                // its DDL lock, held through the destructive step and COMMIT.
                let locked = match replacements.iter().find(|e| e.position == applied + 1) {
                    Some(e) => Some(super::replacement::lock_before(db, inputs, e).await?),
                    None => None,
                };
                operator::migrations("target_execute", source, applied, inputs.migrations.len());
                db.execute_captured(
                    migration,
                    &inputs.config.schema,
                    &inputs.history_schemas,
                    inputs.limits().statement(),
                )
                .await?;
                if let (Adapter::Postgres(pg), Some(heap)) = (db, locked) {
                    pg.confirm_replaced(heap.oid).await?;
                    let observer = connect(inputs, saved).await?;
                    observer.begin_readonly().await?;
                    if json!(observer.identity(&inputs.endpoint).await?)
                        != saved["plan"]["binding"]["target"]
                    {
                        return Err(stale());
                    }
                    let Adapter::Postgres(observer) = &observer else {
                        return Err(stale());
                    };
                    if observer.heap_versions(heap.oid, Some(heap.writer)).await?.1 != heap.versions
                    {
                        return Err(plan_state::catalog(inputs, applied, &[]));
                    }
                }
                // READ COMMITTED now sees foreign keys committed since the
                // prefix check. PostgreSQL still holds the script's write
                // locks, which conflict with adding a key to a written table.
                db.validate_execution_scope(
                    &inputs.config.schema,
                    &inputs.history_schemas,
                    &outside,
                )
                .await?;
                checks(
                    db,
                    &migration.ensures,
                    inputs,
                    &outside,
                    &migration.name,
                    "ensures",
                    report,
                )
                .await?;
            }
            locks = db.relation_locks(&inputs.config.schema).await?;
            let (uncovered, fingerprint) = db
                .fingerprint(
                    &inputs.config.schema,
                    &inputs.history_schemas,
                    &outside,
                    &inputs.endpoint.role,
                    &mut digests,
                )
                .await?;
            if !uncovered.is_empty()
                || !fingerprint
                    .matches(&saved["plan"]["execution"]["prefix_fingerprints"][reference])
            {
                return Err(plan_state::catalog(inputs, reference, &uncovered));
            }
            if let Some(action) = &action {
                if action.kind == "import_legacy_v1" {
                    db.import_legacy_history(&inputs.database_name, &inputs.config.schema)
                        .await?;
                } else {
                    db.record_checkpoint(
                        &inputs.checkpoint(action.count)?,
                        &inputs.database_name,
                        &inputs.config.schema,
                    )
                    .await?;
                }
                if db
                    .writable_history(&inputs.database_name, &inputs.config.schema)
                    .await?
                    != action.after(inputs)?
                {
                    return Err(stale());
                }
            } else {
                db.record_migration(
                    &inputs.migrations[applied],
                    applied + 1,
                    &inputs.database_name,
                    &inputs.config.schema,
                    history.present,
                )
                .await?;
            }
            Ok::<_, Diagnostic>(())
        }
        .await;
        if let Err(d) = work {
            operator::event("rollback", source, None);
            let cleanup = db.rollback().await;
            if d.code == "DB_LOCK_CONFLICT" && cleanup.is_ok() && lock_retries + 1 < LOCK_ATTEMPTS {
                operator::event("lock_conflict_retry", source, None);
                // Nothing committed. Forget this attempt's check results, wait,
                // and run the whole migration transaction again.
                report["assertions"] = assertions_before;
                report["progress"][progress_index]["state"] = json!("not_run");
                tokio::time::sleep(lock_backoff(lock_retries)).await;
                lock_retries += 1;
                report["progress"][progress_index]["lock_retries"] = json!(lock_retries);
                continue;
            }
            report["progress"][progress_index]["state"] =
                json!(if cleanup.is_ok() { "failed" } else { "unknown" });
            report["cleanup"] = json!(if cleanup.is_ok() { "pass" } else { "unknown" });
            return Err(d);
        }
        report["progress"][progress_index]["phase"] = json!("commit");
        operator::event("commit", source, None);
        db.commit().await?;
        if action.is_some() {
            operator::event("adoption_committed", None, None);
        } else {
            operator::migrations("committed", source, applied + 1, inputs.migrations.len());
        }
        report["progress"][progress_index]["state"] = json!("committed");
        report["progress"][progress_index]["lock_retries"] = json!(lock_retries);
        if let Some(locks) = locks {
            report["progress"][progress_index]["locks"] = locks;
        }
        lock_retries = 0;
        if let Some(action) = &action {
            mark_counts(report, &action.after(inputs)?);
            report["outcome"] = json!("pass");
            return Ok(());
        }
        report["covered_count"] = json!(applied + 1);
        report["applied_count"] = json!(history.counts()["applied_count"].as_u64().unwrap() + 1);
        // Do not re-lock every managed table only to learn nothing is pending.
        // That extra lock pass can deadlock with live application writers.
        if applied + 1 == inputs.migrations.len() {
            report["outcome"] = json!("pass");
            return Ok(());
        }
    }
}

/// Run one lone CREATE INDEX CONCURRENTLY. The attempt is committed as
/// `running` before the build; the build runs outside any transaction while
/// the advisory lock excludes other migrators; a short transaction then
/// verifies the planned catalog and marks the attempt `applied`. A failed
/// build drops its invalid index and deletes the attempt. Anything this run
/// cannot finish leaves the attempt for `ntnt db reconcile`.
async fn build_concurrent(
    db: &Adapter,
    inputs: &CapturedInputs,
    saved: &Value,
    report: &mut Value,
    applied: usize,
    history: &History,
    index: &super::analysis::ConcurrentIndex,
) -> Result<()> {
    let schema = &inputs.config.schema;
    let migration = &inputs.migrations[applied];
    let progress = &mut report["progress"][applied];
    progress["non_transactional"] = json!(true);
    if let Err(d) = db
        .record_attempt(
            migration,
            applied + 1,
            &inputs.database_name,
            schema,
            history.present,
        )
        .await
    {
        progress["state"] = json!("failed");
        return Err(d);
    }
    progress["state"] = json!("unknown");
    progress["phase"] = json!("record_attempt");
    operator::event("commit_attempt", Some(&migration.name), None);
    db.commit().await?;
    progress["attempt_recorded"] = json!(true);
    progress["phase"] = json!("build");
    let limit = inputs.limits().statement();
    if let Err(d) = db
        .build_concurrent_index(migration, schema, &inputs.history_schemas, limit)
        .await
    {
        // Delete the attempt only once the index is confirmed absent. A build
        // can succeed and still return an error (e.g. restoring settings
        // failed); a valid or unknown index keeps the attempt for reconcile.
        let cleanup = async {
            let mut dropped = false;
            let planned = &saved["plan"]["execution"]["prefix_fingerprints"];
            if planned[applied] == planned[applied + 1] {
                // An IF NOT EXISTS no-op did not own an index to clean up.
                return Ok(None);
            }
            if db.index_validity(schema, &index.name).await? == Some(false) {
                db.drop_invalid_index(schema, &index.name, limit).await?;
                dropped = true;
            }
            if db.index_validity(schema, &index.name).await?.is_some() {
                return Ok::<_, Diagnostic>(None);
            }
            db.begin_migration(schema).await?;
            db.resolve_attempt(applied + 1, false).await?;
            db.commit().await?;
            Ok(Some(if dropped {
                "dropped_invalid_index"
            } else {
                "pass"
            }))
        }
        .await;
        match cleanup {
            Ok(Some(done)) => {
                progress["state"] = json!("failed");
                progress["cleanup"] = json!(done);
            }
            Ok(None) => progress["cleanup"] = json!("attempt_retained"),
            Err(_) => progress["cleanup"] = json!("unknown"),
        }
        return Err(d);
    }
    progress["phase"] = json!("record");
    let base = validate(inputs, saved)?;
    let position = locked_attempt(db, inputs, saved, base).await?;
    let catalog = db
        .catalog(
            schema,
            &inputs.history_schemas,
            &outside_objects(saved)?,
            &inputs.endpoint.role,
        )
        .await?;
    if position != applied + 1 {
        // `history` takes covered counts, not ledger positions: the plan
        // was made with `base` covered, and the ledger now covers the
        // migrations before the attempt.
        return Err(plan_state::history(
            inputs,
            base,
            position.saturating_sub(1),
        ));
    }
    if !catalog.uncovered.is_empty()
        || !Fingerprint::of(&catalog)
            .matches(&saved["plan"]["execution"]["prefix_fingerprints"][applied + 1])
    {
        return Err(plan_state::catalog(inputs, applied + 1, &catalog.uncovered));
    }
    db.resolve_attempt(position, true).await?;
    progress["phase"] = json!("commit");
    operator::event("commit", Some(&migration.name), None);
    db.commit().await?;
    operator::migrations(
        "committed",
        Some(&migration.name),
        applied + 1,
        inputs.migrations.len(),
    );
    progress["state"] = json!("committed");
    Ok(())
}

/// Open a migration transaction and require history to end in exactly one
/// `running` attempt for the next captured migration, within this plan.
/// Returns its 1-based position; the caller reads the required catalog scope.
async fn locked_attempt(
    db: &Adapter,
    inputs: &CapturedInputs,
    saved: &Value,
    base: usize,
) -> Result<usize> {
    let (_, history) = attempt_snapshot(db, inputs, saved).await?;
    let (applied, attempt) = super::report::prefix_with_attempt(&history, inputs)?;
    let position = attempt.ok_or_else(|| {
        Diagnostic::new(
            "DB_RECONCILE_MISMATCH",
            "The running attempt disappeared while it was being resolved; nothing was changed.",
        )
    })?;
    if applied < base || applied + 1 != position {
        return Err(plan_state::history(inputs, base, applied));
    }
    Ok(position)
}

async fn attempt_snapshot(
    db: &Adapter,
    inputs: &CapturedInputs,
    saved: &Value,
) -> Result<(Identity, History)> {
    db.begin_migration(&inputs.config.schema).await?;
    let identity = db.identity(&inputs.endpoint).await?;
    // Reconcile accepts a 0.6.1 binding here too. Migrate gets here only after
    // locked_prefix compared the binding exactly on this same session.
    let planned = &saved["plan"]["binding"]["target"];
    if !reconcile_target_matches(&json!(&identity), planned) {
        return Err(plan_state::target(
            planned,
            &json!(&identity),
            &inputs.config.engine,
        ));
    }
    let history = db
        .writable_history(&inputs.database_name, &inputs.config.schema)
        .await?;
    Ok((identity, history))
}

async fn own_attempt(
    inputs: &CapturedInputs,
    saved: &Value,
) -> Result<(Adapter, Identity, History)> {
    let db = operator::interruptible(connect(inputs, saved)).await?;
    operator::event("acquire_ownership", None, None);
    let snapshot = operator::interruptible(async {
        db.own_migrations(inputs.limits().migrator_wait()).await?;
        attempt_snapshot(&db, inputs, saved).await
    })
    .await;
    if snapshot.as_ref().is_err_and(|d| d.code == "DB_CANCELLED") {
        let _ = cancel_and_rollback(&db).await;
    }
    let (identity, history) = snapshot?;
    Ok((db, identity, history))
}

/// These artifacts did not positively bind the extent of the inspected
/// catalog. Current concurrent-index plans always attest native replay.
fn ambiguous_legacy_scope(inputs: &CapturedInputs, saved: &Value) -> bool {
    let plan = &saved["plan"];
    inputs.config.engine == "postgresql"
        && plan["execution"].get("replay").is_none()
        && plan["execution"].get("outside_objects").is_none()
        && plan["binding"]["canonicalization_version"] == 1
}

struct LegacyReference {
    prefix: Catalog,
    outside: Vec<String>,
    primary_only: bool,
}

impl LegacyReference {
    /// Today's complete catalog must match replay of the applied prefix.
    /// Ignore only the two entries for the index this step added. The exact
    /// historical approval is checked separately, including its definition.
    fn matches(&self, live: &Catalog, index: &str, validity: Option<bool>) -> bool {
        if !live.uncovered.is_empty() || !self.prefix.uncovered.is_empty() {
            return false;
        }
        let index_key = format!("index:{index}");
        if validity.is_some() && !self.prefix.objects.contains_key(&index_key) {
            let relation = format!("relation:{index}");
            return !self.prefix.objects.contains_key(&relation)
                && live.objects.contains_key(&relation)
                && live.objects.contains_key(&index_key)
                && live.objects.len() == self.prefix.objects.len() + 2
                && self
                    .prefix
                    .objects
                    .iter()
                    .all(|(k, v)| live.objects.get(k) == Some(v));
        }
        validity != Some(false) && live.objects == self.prefix.objects
    }
}

/// Supplement a legacy approval, never replace it: first match the *full*
/// current scope to the independently replayed prefix, then return the view
/// whose before/after fingerprint must match the original plan.
async fn recovery_catalog(
    db: &Adapter,
    inputs: &CapturedInputs,
    outside: &[String],
    reference: Option<&LegacyReference>,
    index: &str,
    validity: Option<bool>,
) -> Result<Option<Catalog>> {
    let schema = &inputs.config.schema;
    let role = &inputs.endpoint.role;
    let full = db
        .catalog(
            schema,
            &inputs.history_schemas,
            reference.map_or(outside, |r| &r.outside),
            role,
        )
        .await?;
    if !full.uncovered.is_empty() {
        return Ok(None);
    }
    if let Some(r) = reference {
        if !r.matches(&full, index, validity) {
            return Ok(None);
        }
        if r.primary_only {
            let original = db.catalog(schema, &[], &[], role).await?;
            return Ok(original.uncovered.is_empty().then_some(original));
        }
    }
    Ok(Some(full))
}

/// `ntnt db reconcile`: resolve a `running` attempt left by an interrupted
/// non-transactional migration. It never runs migration SQL on the target. It records the
/// attempt only if the planned index exists and is valid, rolls it back
/// (dropping an invalid index) only if the database is exactly the plan's
/// state before or after it, and otherwise changes nothing.
pub(super) async fn reconcile_attempt(
    inputs: &CapturedInputs,
    saved: &Value,
    files: plan_state::Files<'_>,
    rerun: &str,
    report: &mut Value,
) -> Result<()> {
    let base = validate_descriptor(inputs, saved, files, true)?;
    if Adoption::from_plan(inputs, saved)?.is_some() {
        return Err(Diagnostic::new(
            "DB_CONFIG",
            "Adoption plans have no non-transactional attempts to reconcile.",
        ));
    }
    authorize(inputs, saved, "reconcile", rerun)?;
    report["database"] = json!(inputs.database_name);
    report["target"] = json!({"name":inputs.target_name,"schema":inputs.config.schema});
    report["plan_digest"] = saved["plan_digest"].clone();
    report_limits(inputs, report);
    let budget = inputs.limits().work_deadline();
    let until = tokio::time::Instant::now() + budget;
    work_deadline(reconcile_owned(inputs, saved, base, until, report), budget).await
}

async fn reconcile_owned(
    inputs: &CapturedInputs,
    saved: &Value,
    base: usize,
    until: tokio::time::Instant,
    report: &mut Value,
) -> Result<()> {
    let schema = &inputs.config.schema;
    let fingerprints = &saved["plan"]["execution"]["prefix_fingerprints"];
    let (mut db, identity, history) = own_attempt(inputs, saved).await?;
    report["target"]["identity"] = identity.report_value();
    let (applied, attempt) = super::report::prefix_with_attempt(&history, inputs)?;
    if attempt.is_none() {
        db.rollback().await?;
        report["reconciliation"] = json!({"outcome":"pass","resolution":"none"});
        report["outcome"] = json!("pass");
        return Ok(());
    }
    // Only an attempt this plan can explain is resolved.
    let mismatch = |name: &str| {
        let mut d = Diagnostic::new(
            "DB_RECONCILE_MISMATCH",
            "The database matches neither the plan's state before this migration nor after it.",
        );
        d.source = Some(name.to_string());
        d
    };
    let source = inputs.migrations[applied].name.clone();
    let index = pending_concurrent_index(inputs, applied).ok_or_else(|| mismatch(&source))?;
    if applied < base {
        return Err(plan_state::history(inputs, base, applied));
    }
    let reference = if ambiguous_legacy_scope(inputs, saved) {
        // No target session, locks or transaction survive scratch replay.
        db.rollback().await?;
        drop(db);
        let (prefix, outside) =
            super::report::legacy_recovery_prefix(inputs, &identity, applied, until, report)
                .await?;
        let (again, identity_again, history_again) = own_attempt(inputs, saved).await?;
        if json!(identity_again) != json!(identity) || history_again != history {
            return Err(Diagnostic::new("DB_TARGET_CHANGED", "Target identity or migration history changed during recovery inspection; the attempt was not resolved."));
        }
        db = again;
        let primary_only = !Fingerprint::of(&prefix).matches(&fingerprints[applied]);
        Some(LegacyReference {
            prefix,
            outside,
            primary_only,
        })
    } else {
        None
    };
    operator::event("reconcile_attempt", Some(&source), None);
    let result = operator::interruptible(async {
    if db.index_building(schema, &index.name).await? {
        let mut d = Diagnostic::new(
            "DB_ATTEMPT_ACTIVE",
            "The attempt's index is still being built by another session.",
        );
        d.source = Some(index.name.clone());
        return Err(d);
    }
    let outside = outside_objects(saved)?;
    let validity = db.index_validity(schema, &index.name).await?;
    report["reconciliation"] = json!({
        "source": source,
        "observed_index": match validity { Some(true) => "valid", Some(false) => "invalid", None => "absent" },
    });
    let catalog = recovery_catalog(
        &db,
        inputs,
        &outside,
        reference.as_ref(),
        &index.name,
        validity,
    )
    .await?
    .ok_or_else(|| mismatch(&index.name))?;
    let resolution = match validity {
        Some(true) => {
            let before = &fingerprints[applied];
            let after = &fingerprints[applied + 1];
            if !Fingerprint::of(&catalog).matches(after)
                || reference.as_ref().is_some_and(|r| {
                    if r.prefix
                        .objects
                        .contains_key(&format!("index:{}", index.name))
                    {
                        before != after
                    } else {
                        !index_addition_matches(catalog, &index.name, before, after)
                    }
                })
            {
                return Err(mismatch(&index.name));
            }
            db.resolve_attempt(applied + 1, true).await?;
            pending_write(report, "completed");
            db.commit().await?;
            "completed"
        }
        Some(false) => {
            // Treated as finished, the invalid index must make the catalog
            // exactly the planned one; only then is it ours to drop. Its
            // stored value too, when that differs (#460).
            if !index_addition_matches(
                catalog,
                &index.name,
                &fingerprints[applied],
                &fingerprints[applied + 1],
            ) {
                return Err(mismatch(&index.name));
            }
            db.rollback().await?;
            pending_write(report, "dropped_invalid_index");
            operator::event("drop_invalid_index", Some(&source), None);
            db.drop_invalid_index(schema, &index.name, inputs.limits().statement())
                .await?;
            report["reconciliation"]["dropped_invalid_index"] = json!(true);
            report["reconciliation"]["outcome"] = json!("fail");
            let position = locked_attempt(&db, inputs, saved, base).await?;
            let after =
                recovery_catalog(&db, inputs, &outside, reference.as_ref(), &index.name, None)
                    .await?;
            if position != applied + 1
                || !after.is_some_and(|c| Fingerprint::of(&c).matches(&fingerprints[applied]))
            {
                let mut d = Diagnostic::new(
                    "DB_RECONCILE_INCOMPLETE",
                    "The invalid index was dropped, but the database then differed from the plan's state before this migration; the attempt was kept.",
                );
                d.source = Some(index.name.clone());
                return Err(d);
            }
            db.resolve_attempt(position, false).await?;
            pending_write(report, "rolled_back");
            db.commit().await?;
            "rolled_back"
        }
        None => {
            if !Fingerprint::of(&catalog).matches(&fingerprints[applied]) {
                return Err(mismatch(&index.name));
            }
            db.resolve_attempt(applied + 1, false).await?;
            pending_write(report, "not_started");
            db.commit().await?;
            "not_started"
        }
    };
    report["reconciliation"]["resolution"] = json!(resolution);
    report["reconciliation"]["outcome"] = json!("pass");
    if let Some(r) = report["reconciliation"].as_object_mut() {
        r.remove("pending_write");
    }
    report["outcome"] = json!("pass");
    Ok(())
    }).await;
    if result.as_ref().is_err_and(|d| d.code == "DB_CANCELLED") {
        let cleanup = cancel_and_rollback(&db).await;
        report["cleanup"] = json!(if cleanup.is_ok() { "pass" } else { "unknown" });
        report["reconciliation"]["outcome"] = json!("unknown");
    }
    result
}

fn index_addition_matches(
    mut catalog: super::model::Catalog,
    name: &str,
    before: &Value,
    after: &Value,
) -> bool {
    let key = format!("index:{name}");
    for object in catalog
        .objects
        .get_mut(&key)
        .into_iter()
        .chain(catalog.stored.get_mut(&key))
    {
        for flag in ["valid", "ready", "live"] {
            object[flag] = json!(true);
        }
    }
    if !Fingerprint::of(&catalog).matches(after) {
        return false;
    }
    // An index is both a pg_index object and a relation. Test the proposed
    // removal in memory; IF NOT EXISTS may have planned no addition at all.
    omit_index(&mut catalog, name) && Fingerprint::of(&catalog).matches(before)
}

fn omit_index(catalog: &mut Catalog, name: &str) -> bool {
    for key in [format!("index:{name}"), format!("relation:{name}")] {
        if catalog.objects.remove(&key).is_none() {
            return false;
        }
        catalog.stored.remove(&key);
    }
    true
}

/// Mark a reconciliation write whose outcome is not yet acknowledged. A lost
/// commit or interrupted DROP then reports `unknown`, not `fail`.
fn pending_write(report: &mut Value, write: &str) {
    report["reconciliation"]["pending_write"] = json!(write);
    report["reconciliation"]["outcome"] = json!("unknown");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invalid_index_belongs_to_the_build_only_if_the_plan_added_it() {
        let mut before = super::super::model::Catalog::default();
        before
            .objects
            .insert("relation:t".into(), json!({"kind":"r"}));
        let mut completed = before.clone();
        completed
            .objects
            .insert("relation:t_id".into(), json!({"kind":"i"}));
        completed.objects.insert(
            "index:t_id".into(),
            json!({"valid":true,"ready":true,"live":true}),
        );
        let mut interrupted = completed.clone();
        interrupted.objects.get_mut("index:t_id").unwrap()["valid"] = json!(false);
        let digest = |c: &super::super::model::Catalog| json!(Fingerprint::of(c).stable);
        let end = digest(&completed);
        assert!(index_addition_matches(
            interrupted.clone(),
            "t_id",
            &digest(&before),
            &end
        ));
        // IF NOT EXISTS found the index already present: same approved state
        // on either side of the step. Its later invalidity is not ours to undo.
        assert!(!index_addition_matches(interrupted, "t_id", &end, &end));
    }

    /// Captured inputs for a one-target PostgreSQL manifest plus `extra` TOML.
    fn captured(extra: &str) -> (tempfile::TempDir, CapturedInputs) {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("migrations")).unwrap();
        let manifest = project.path().join("ntnt.toml");
        std::fs::write(
            &manifest,
            format!(
                r#"
[databases.app]
engine = "postgresql"
schema = "app"
migrations_dir = "migrations"
[databases.app.targets.test]
connection_secret = "DB_TARGET"
database = "target"
role = "owner"
[secrets.DB_TARGET]
{extra}"#
            ),
        )
        .unwrap();
        let inputs = CapturedInputs::load(&manifest, "test", None).unwrap();
        (project, inputs)
    }
    /// A descriptor fixture for the pure validator, not database evidence.
    fn descriptor(inputs: &CapturedInputs) -> Value {
        let fingerprint = "a".repeat(64);
        json!({
            "binding": {"format_version":1,"applied_count":0,
                "expected_base_digest":fingerprint,"base_catalog_digest":fingerprint,
                "base_history_digest":fingerprint,"adapter":"postgresql-catalog-v1",
                "canonicalization_version":1,"input_digest":inputs.input_digest,
                "policy_digest":inputs.policy_digest,"database":"app",
                "target_name":"test","managed_schema":"app"},
            "execution":{"format":"postgresql-transactional-v1","prefix_fingerprints":[fingerprint]},
            "candidate":{"outcome":"pass","fingerprint":fingerprint},
            "authorized":false,"executable":false,"classification":"requires_review","pending":[]
        })
    }
    fn saved(plan: &Value) -> Value {
        json!({"format_version":1,"outcome":"pass",
            "plan_digest":json_digest(plan),"plan":plan})
    }

    #[test]
    fn plans_bind_limits_and_plans_without_them_imply_the_defaults() {
        let (_project, inputs) = captured("");
        let mut plan = descriptor(&inputs);
        // Saved before plans recorded limits: the defaults are implied.
        assert_eq!(validate(&inputs, &saved(&plan)).unwrap(), 0);
        for (limits, valid) in [
            (
                json!({"statement_seconds":90,"migrator_wait_seconds":5}),
                true,
            ),
            (
                json!({"statement_seconds":91,"migrator_wait_seconds":5}),
                false,
            ),
            (json!({"statement_seconds":90}), false),
            (
                json!({"runtime":"operator-v1","statement_seconds":null,"migrator_wait_seconds":5}),
                true,
            ),
            (
                json!({"runtime":"operator-v1","statement_seconds":90,"migrator_wait_seconds":5}),
                false,
            ),
            (
                json!({"runtime":"unknown","statement_seconds":null,"migrator_wait_seconds":5}),
                false,
            ),
            (Value::Null, false),
        ] {
            plan["execution"]["limits"] = limits.clone();
            assert_eq!(validate(&inputs, &saved(&plan)).is_ok(), valid, "{limits}");
        }
        // Specifying only a contention budget is not choosing a work deadline.
        let (_project, wait_only) =
            captured("[databases.app.limits]\nmigrator_wait_seconds = 15\n");
        let current = super::super::WorkPolicy::new_plan(&wait_only);
        let mut wait_plan = descriptor(&wait_only);
        wait_plan["execution"]["limits"] = current.descriptor(&wait_only).unwrap();
        assert_eq!(
            wait_plan["execution"]["limits"],
            json!({"runtime":"operator-v1","statement_seconds":null,"migrator_wait_seconds":15})
        );
        assert_eq!(validate(&wait_only, &saved(&wait_plan)).unwrap(), 0);
        // Declared limits are bound exactly, never implied.
        let (_project, limited) = captured("[databases.app.limits]\nstatement_seconds = 600\n");
        let mut plan = descriptor(&limited);
        for (limits, valid) in [
            (None, false),
            (
                Some(json!({"statement_seconds":90,"migrator_wait_seconds":5})),
                false,
            ),
            (
                Some(json!({"statement_seconds":600,"migrator_wait_seconds":5})),
                true,
            ),
        ] {
            if let Some(limits) = limits {
                plan["execution"]["limits"] = limits;
            }
            let result = validate(&limited, &saved(&plan));
            assert_eq!(result.is_ok(), valid, "{plan}");
            if !valid {
                assert_eq!(result.unwrap_err().code, "DB_PLAN_STALE");
            }
        }
    }

    /// #423: a stale plan names the binding that changed, and an edited plan
    /// is invalid rather than a plan for another target.
    #[test]
    fn stale_plans_name_the_binding_that_changed() {
        let (_project, inputs) = captured("");
        let plan = descriptor(&inputs);
        let refusal = |inputs: &CapturedInputs, saved: &Value| validate(inputs, saved).unwrap_err();
        // Limits are named field by field.
        let mut limited = plan.clone();
        limited["execution"]["limits"] = json!({"statement_seconds":91,"migrator_wait_seconds":5});
        let d = refusal(&inputs, &saved(&limited));
        assert_eq!(d.code, "DB_PLAN_STALE");
        assert!(
            d.message.contains("[databases.app.limits]")
                && d.message.contains("statement_seconds: plan 91, now 90"),
            "{}",
            d.message
        );
        // Another target, named with the one selected.
        let mut other = plan.clone();
        other["binding"]["target_name"] = json!("staging");
        let d = refusal(&inputs, &saved(&other));
        assert_eq!(
            d.message,
            "The saved plan was planned for database app, target staging; this run selected database app, target test."
        );
        assert!(
            d.next_action.contains("--database app --target staging"),
            "{}",
            d.next_action
        );
        // The same field changed by hand keeps the old digest: invalid.
        let mut edited = saved(&plan);
        edited["plan"]["binding"]["target_name"] = json!("staging");
        let d = refusal(&inputs, &edited);
        assert!(
            d.message.starts_with("Saved plan is invalid"),
            "{}",
            d.message
        );
        assert!(!d.message.contains("staging"), "{}", d.message);
        // A blocked plan says so.
        let mut blocked = saved(&plan);
        blocked["outcome"] = json!("unknown");
        let d = refusal(&inputs, &blocked);
        assert!(
            d.message
                .starts_with("Saved plan is blocked: its outcome is unknown"),
            "{}",
            d.message
        );
        // Another configuration for the database.
        let (_changed, changed) =
            captured("[databases.app.adoption_checks]\nok = \"SELECT true\"\n");
        let d = refusal(&changed, &saved(&plan));
        assert!(
            d.message
                .starts_with("[databases.app] in the manifest changed after the plan was made"),
            "{}",
            d.message
        );
        // A migration added after the plan.
        let (project, _) = captured("");
        std::fs::write(
            project.path().join("migrations/0001_initial.sql"),
            "CREATE TABLE app.t(id int);",
        )
        .unwrap();
        let added = CapturedInputs::load(&project.path().join("ntnt.toml"), "test", None).unwrap();
        let d = refusal(&added, &saved(&descriptor(&inputs)));
        assert_eq!(
            d.message,
            "0001_initial.sql was added to migrations/ after the plan was made."
        );
    }

    #[test]
    fn missing_fingerprints_are_bound_to_the_recorded_checkpoint() {
        let (project, _) = captured("");
        for i in 1..=3 {
            std::fs::write(
                project.path().join(format!("migrations/000{i}_table.sql")),
                format!("CREATE TABLE app.t{i}(id integer);"),
            )
            .unwrap();
        }
        let inputs = CapturedInputs::load(&project.path().join("ntnt.toml"), "test", None).unwrap();
        let mut plan = descriptor(&inputs);
        plan["binding"]["applied_count"] = json!(3);
        let history = plan_state::adopted_ledger(&inputs, 2, 3).unwrap();
        plan["binding"]["base_history_digest"] = json!(json_digest(&history));
        let f = &"a".repeat(64);
        for (fingerprints, valid) in [
            (json!([f, f, f, f]), true), // existing dense saved plan
            (json!([null, null, f, f]), true),
            (json!([null, f, f, f]), false), // another checkpoint
            (json!([null, null, null, f]), false), // missing the checkpoint itself
            (json!([null, f, null, f]), false), // hole after the first digest
            (json!([null, null, f, null]), false), // missing the candidate
        ] {
            plan["execution"]["prefix_fingerprints"] = fingerprints;
            assert_eq!(validate(&inputs, &saved(&plan)).is_ok(), valid, "{plan}");
        }
    }

    #[test]
    fn applied_count_cannot_wrap_into_a_valid_prefix() {
        let (_project, inputs) = captured("");
        let mut plan = descriptor(&inputs);
        assert_eq!(validate(&inputs, &saved(&plan)).unwrap(), 0);
        for value in [
            json!(1),
            json!(u64::from(u32::MAX) + 1),
            json!(u64::MAX),
            json!(-1),
            Value::Null,
        ] {
            plan["binding"]["applied_count"] = value;
            assert_eq!(
                validate(&inputs, &saved(&plan)).unwrap_err().code,
                "DB_PLAN_STALE"
            );
        }
    }

    #[test]
    fn reconcile_accepts_a_0_6_1_binding_only_over_plaintext() {
        let identity = |transport: Value| {
            json!({"cluster":"7","database_oid":16384,"database":"app","role":"owner",
                "version":170004,"settings":{"encoding":"UTF8"},"authority":{"roles":[]},
                "transport":transport})
        };
        let plaintext = identity(
            json!({"sslmode":"disable","roots":null,"tls_version":null,"server_ssl":false}),
        );
        let tls = identity(
            json!({"sslmode":"verify-full","roots":"system","tls_version":"TLSv1.3","server_ssl":true}),
        );
        let unverified = identity(
            json!({"sslmode":"require","roots":null,"tls_version":"TLSv1.3","server_ssl":true}),
        );
        // ntnt 0.6.1 bound the same identity without a transport.
        let mut legacy = plaintext.clone();
        legacy.as_object_mut().unwrap().remove("transport");
        assert!(reconcile_target_matches(&plaintext, &legacy));
        assert!(!reconcile_target_matches(&tls, &legacy));
        assert!(!reconcile_target_matches(&unverified, &legacy));
        // Every other field must still be equal.
        let mut moved = legacy.clone();
        moved["cluster"] = json!("8");
        assert!(!reconcile_target_matches(&plaintext, &moved));
        let mut partial = legacy.clone();
        partial.as_object_mut().unwrap().remove("role");
        assert!(!reconcile_target_matches(&plaintext, &partial));
        // A binding with a transport compares exactly.
        assert!(reconcile_target_matches(&plaintext, &plaintext));
        assert!(reconcile_target_matches(&tls, &tls));
        assert!(!reconcile_target_matches(&plaintext, &tls));
        assert!(!reconcile_target_matches(&tls, &plaintext));
        assert!(!reconcile_target_matches(&unverified, &tls));
    }

    #[test]
    fn work_deadline_retains_prefix_and_identifies_unacknowledged_commit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut progress = json!({"progress":[]});
        let error = runtime
            .block_on(work_deadline(
                async {
                    progress["progress"] = json!([
                        {"state":"committed","phase":"commit"},
                        {"state":"unknown","phase":"commit"},
                        {"state":"not_run"}
                    ]);
                    std::future::pending::<Result<()>>().await
                },
                std::time::Duration::from_millis(5),
            ))
            .unwrap_err();
        assert_eq!(error.code, "DB_TIMEOUT");
        assert_eq!(progress["progress"][0]["state"], "committed");
        assert_eq!(uncertain_commit(&progress), Some(1));
        progress["progress"][1]["state"] = json!("committed");
        assert_eq!(uncertain_commit(&progress), None);
    }

    /// A plan records every outside object its replay found, whatever the
    /// length of its key (a routine's identity arguments can run to
    /// thousands of characters) or the number of keys, so `migrate` must
    /// accept what `plan` wrote (#420, review r4654889050).
    #[test]
    fn plans_keep_every_outside_object_key_planning_records() {
        let long = format!(
            "public.routine:record({})",
            vec!["at timestamp with time zone"; 70].join(", ")
        );
        assert!(long.len() > 1024);
        let many: Vec<String> = (0..10_001)
            .map(|i| format!("public.relation:t{i:05}"))
            .collect();
        for keys in [vec![long], many] {
            let saved = json!({"plan": {"execution": {"outside_objects": keys.clone()}}});
            assert_eq!(outside_objects(&saved).unwrap(), keys);
        }
        // Still stale: an empty list, an empty key, keys out of order or
        // repeated, and a value that is not a list.
        for bad in [
            json!([]),
            json!([""]),
            json!(["b", "a"]),
            json!(["a", "a"]),
            json!("a"),
        ] {
            let saved = json!({"plan": {"execution": {"outside_objects": bad.clone()}}});
            assert!(outside_objects(&saved).is_err(), "{bad}");
        }
    }
}
