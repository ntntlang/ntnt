//! Restoration inside the interrupted-recovery transaction (not normal cleanup).
//! The caller has authenticated the marker, holds the recovery lock and a fixed
//! snapshot, and must roll back on error. Call before removing the marker.
//! These are snapshot proofs, not locks: before commit the caller must also
//! bind native DDL's actual targets and implicit effects (including shared
//! ACL dependencies) to the proven, committed versions on the same primary.

use super::{
    quote, setting_value, unproven, Marker, Postgres, Result, DATABASE_GRANTS, PUBLIC_GRANTS,
};
use std::collections::{BTreeMap, BTreeSet};

// Compare the low 32 bits only within the caller's checked marker horizon.
// Reject future, special and stale IDs even if mixed with real ones.
const WRITERS: &str = r#"SELECT CASE WHEN x % 4294967296 >= 3 AND last - x BETWEEN 1 AND 2147483647
 THEN (x % 4294967296)::bigint END
FROM ONLY _ntnt_replay.replay_v1 m CROSS JOIN LATERAL pg_catalog.unnest(m.xids) u(id)
 CROSS JOIN LATERAL (SELECT u.id::text::numeric AS x) low
 CROSS JOIN (SELECT pg_catalog.pg_snapshot_xmax(pg_catalog.pg_current_snapshot())::text::numeric AS last) horizon
WHERE m.id=$1"#;

// Comments are separate catalog tuples. The object's writer cannot authorize
// overwriting a comment, and an absent comment has no visible writer at all.
const STATE: &str = r#"SELECT d.datname::text, d.datdba, d.xmin::text::bigint, d.datconnlimit,
 dc.description, dc.xmin::text::bigint, n.nspowner, n.xmin::text::bigint, nc.description, nc.xmin::text::bigint,
 pg_catalog.pg_has_role(me.oid, n.nspowner, 'USAGE') AS can_act_as_owner
FROM pg_catalog.pg_database d JOIN pg_catalog.pg_roles me ON me.oid=d.datdba
 JOIN pg_catalog.pg_namespace n ON n.oid=$2 AND n.nspname='public'
 JOIN pg_catalog.pg_roles owner ON owner.oid=n.nspowner AND owner.rolname::text=$3
 LEFT JOIN pg_catalog.pg_shdescription dc ON dc.classoid='pg_catalog.pg_database'::pg_catalog.regclass AND dc.objoid=d.oid
 LEFT JOIN pg_catalog.pg_description nc ON nc.classoid='pg_catalog.pg_namespace'::pg_catalog.regclass AND nc.objoid=n.oid AND nc.objsubid=0
WHERE d.oid=$1 AND d.datname=pg_catalog.current_database() AND me.rolname=session_user AND session_user=current_user"#;

// A key is a grant *by* a particular grantor. Keep identical delegated
// grants; refuse a delta that would have to impersonate their grantor.
// The caller verifies the original numeric grantor/grantee identities before
// planning and the actual effective ACLs after executing the named commands.
const DELTAS: &str = r#" SELECT grantor, grantee, privilege_type, h.is_grantable, w.is_grantable, r.rolname::text FROM have h FULL JOIN want w USING (grantor, grantee, privilege_type)
 LEFT JOIN pg_catalog.pg_roles r ON r.oid=grantee
 WHERE h.is_grantable IS DISTINCT FROM w.is_grantable
 ORDER BY grantor, grantee, privilege_type"#;

struct Plan<'a> {
    marker: &'a Marker,
    writers: &'a BTreeSet<i64>,
    sql: Vec<String>,
}

impl Plan<'_> {
    fn change(&mut self, xmin: Option<i64>, sql: String, object: &str) -> Result<()> {
        if !xmin.is_some_and(|x| self.writers.contains(&x)) {
            return Err(unproven(
                self.marker,
                "a changed catalog row is missing or its writer is not recorded by the replay.",
                &[object.into()],
            ));
        }
        if self.sql.len() >= 1024 {
            return Err(unproven(
                self.marker,
                "restoration would exceed 1024 individual catalog changes.",
                &[],
            ));
        }
        self.sql.push(sql);
        Ok(())
    }

    fn comment(
        &mut self,
        target: &str,
        xmin: Option<i64>,
        have: Option<&str>,
        want: Option<&str>,
    ) -> Result<()> {
        if have != want {
            let literal = want.map_or_else(|| "NULL".into(), |v| setting_value("", v));
            self.change(xmin, format!("COMMENT ON {target} IS {literal}"), target)?;
        }
        Ok(())
    }

    async fn acl(
        &mut self,
        pg: &Postgres,
        target: &str,
        owner: u32,
        xmin: i64,
        schema: bool,
        can_act_as_owner: bool,
    ) -> Result<()> {
        let marker = self.marker;
        let rows = if schema {
            pg.rows(
                &format!("{PUBLIC_GRANTS} {DELTAS}"),
                &[&marker.public.acl, &marker.public.owner],
            )
            .await?
        } else {
            pg.rows(
                &format!("{DATABASE_GRANTS} {DELTAS}"),
                &[&marker.database.acl],
            )
            .await?
        };
        for r in rows {
            let grantor: u32 = r.get(0);
            let grantee: u32 = r.get(1);
            let privilege: &str = r.get(2);
            let have: Option<bool> = r.get(3);
            let want: Option<bool> = r.get(4);
            if !can_act_as_owner
                || grantor != owner
                || (grantee == 0 && want == Some(true))
                || !matches!(
                    (schema, privilege),
                    (true, "USAGE" | "CREATE") | (false, "CONNECT" | "CREATE" | "TEMPORARY")
                )
            {
                return Err(unproven(
                    marker,
                    "a privilege delta is not a supported owner grant.",
                    &[target.into()],
                ));
            }
            let who = if grantee == 0 {
                "PUBLIC".into()
            } else {
                quote(r.try_get::<_, &str>(5).map_err(|_| {
                    unproven(
                        marker,
                        "a privilege names an unknown role.",
                        &[target.into()],
                    )
                })?)
            };
            if let Some(sql) = privilege_delta(privilege, target, &who, have, want) {
                self.change(Some(xmin), sql, target)?;
            }
        }
        Ok(())
    }
}

/// Unlike normal (same-session) cleanup, never recreate a missing settings
/// row. A changed or removed *entry* in a still-present row has that row's
/// writer as evidence. Do not coalesce missing, duplicate or malformed rows.
type Key = (u32, u32);
type Entries = BTreeMap<String, String>;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSettings {
    database: u32,
    role: u32,
    config: Vec<String>,
}

fn entries(config: &[String]) -> Option<Entries> {
    let mut out = Entries::new();
    for entry in config {
        let (name, value) = entry.split_once('=')?;
        if name.is_empty()
            || out
                .insert(name.to_ascii_lowercase(), value.to_owned())
                .is_some()
        {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn baseline(text: &str) -> Option<BTreeMap<Key, Vec<String>>> {
    let mut out = BTreeMap::new();
    for row in serde_json::from_str::<Vec<StoredSettings>>(text).ok()? {
        entries(&row.config)?;
        if out.insert((row.database, row.role), row.config).is_some() {
            return None;
        }
    }
    Some(out)
}

const SETTINGS: &str = "SELECT s.setdatabase, s.setrole, s.setconfig, s.xmin::text::bigint FROM pg_catalog.pg_db_role_setting s WHERE s.setdatabase=$1 OR s.setrole=$2 ORDER BY s.setdatabase,s.setrole";

async fn settings(pg: &Postgres, plan: &mut Plan<'_>, db: &str, me: u32) -> Result<()> {
    let marker = plan.marker;
    let invalid = || {
        unproven(
            marker,
            "a database/role settings snapshot is unreadable or ambiguous.",
            &[],
        )
    };
    let mut want = baseline(&marker.database.settings).ok_or_else(invalid)?;
    let db_oid = marker.database_oid;
    for r in pg.rows(SETTINGS, &[&db_oid, &me]).await? {
        let key = (r.get::<_, u32>(0), r.get::<_, u32>(1));
        let config: Vec<String> = r.try_get(2).map_err(|_| invalid())?;
        let have = entries(&config).ok_or_else(invalid)?;
        let original = want.remove(&key);
        if original.as_deref() == Some(config.as_slice()) {
            continue;
        }
        let desired = original.unwrap_or_default();
        let target = match key {
            (d, 0) if d == db_oid => format!("DATABASE {db}"),
            (0, role) if role == me => "ROLE CURRENT_USER".into(),
            (d, role) if d == db_oid && role == me => format!("ROLE CURRENT_USER IN DATABASE {db}"),
            _ => {
                return Err(unproven(
                    marker,
                    "settings of another database or role differ from the marker.",
                    &[],
                ))
            }
        };
        let xmin: i64 = r.get(3);
        let initial_len = plan.sql.len();
        // SET replaces in place but appends an absent setting. Keep the longest
        // baseline prefix already in relative order; reposition only the suffix.
        // When no first key survives, seed it before RESET so a surviving
        // settings row never has to be deleted and recreated.
        let ordered = |config: &[String]| -> Result<Vec<String>> {
            config
                .iter()
                .map(|entry| {
                    entry
                        .split_once('=')
                        .map(|(k, _)| k.to_ascii_lowercase())
                        .ok_or_else(invalid)
                })
                .collect()
        };
        let desired_order = ordered(&desired)?;
        let values = if desired.is_empty() {
            Entries::new()
        } else {
            entries(&desired).ok_or_else(invalid)?
        };
        let mut prefix = 0;
        for name in ordered(&config)? {
            if desired_order.get(prefix) == Some(&name) {
                prefix += 1;
            }
        }
        if prefix == 0 && !desired.is_empty() {
            prefix = 1;
        }
        let (keep, append) = desired_order.split_at(prefix);
        let set = |plan: &mut Plan<'_>, name: &str| -> Result<()> {
            let ident = setting_name(name).ok_or_else(invalid)?;
            plan.change(
                Some(xmin),
                format!(
                    "ALTER {target} SET {ident} TO {}",
                    setting_value(name, &values[name])
                ),
                &target,
            )
        };
        for name in keep {
            if have.get(name) != values.get(name) {
                set(plan, name)?;
            }
        }
        let keep: BTreeSet<_> = keep.iter().collect();
        for name in have.keys().filter(|k| !keep.contains(k)) {
            let ident = setting_name(name).ok_or_else(invalid)?;
            plan.change(Some(xmin), format!("ALTER {target} RESET {ident}"), &target)?;
        }
        for name in append {
            set(plan, name)?;
        }
        if initial_len == plan.sql.len() {
            // The raw arrays differ but no supported operation would change
            // them (for example, only the spelling of a setting differs).
            return Err(invalid());
        }
    }
    if !want.is_empty() {
        return Err(unproven(
            marker,
            "a recorded settings row is absent, so its last writer cannot be verified.",
            &[],
        ));
    }
    Ok(())
}

fn setting_name(name: &str) -> Option<String> {
    // Only a single stock GUC identifier. Don't truncate, address custom
    // extension parameters, or turn a marker entry into a bulk operation.
    (!name.is_empty()
        && name != "all"
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
    .then(|| quote(name))
}

async fn plan(pg: &Postgres, marker: &Marker, writers: &BTreeSet<i64>) -> Result<Vec<String>> {
    let rows = pg
        .rows(
            STATE,
            &[
                &marker.database_oid,
                &marker.public.oid,
                &marker.public.owner,
            ],
        )
        .await?;
    let [r] = rows.as_slice() else {
        return Err(unproven(marker, "the scratch database, acting role, or original public schema identity/owner no longer matches.", &[]));
    };
    let mut plan = Plan {
        marker,
        writers,
        sql: Vec::new(),
    };
    let unreadable = |_| {
        unproven(
            marker,
            "a catalog name or comment could not be decoded.",
            &[],
        )
    };
    let db = quote(r.try_get(0).map_err(unreadable)?);
    let target = format!("DATABASE {db}");
    let me: u32 = r.get(1);
    let xmin: i64 = r.get(2);
    plan.acl(pg, &target, me, xmin, false, true).await?;
    plan.acl(pg, "SCHEMA public", r.get(6), r.get(7), true, r.get(10))
        .await?;
    if marker.database.connlimit != r.get::<_, i32>(3) {
        if marker.database.connlimit < -1 || marker.database.connlimit == 0 {
            return Err(unproven(
                marker,
                "the recorded connection limit is not recoverable.",
                &[],
            ));
        }
        plan.change(
            Some(xmin),
            format!(
                "ALTER {target} CONNECTION LIMIT {}",
                marker.database.connlimit
            ),
            &target,
        )?;
    }
    plan.comment(
        &target,
        r.get(5),
        r.try_get(4).map_err(unreadable)?,
        marker.database.comment.as_deref(),
    )?;
    plan.comment(
        "SCHEMA public",
        r.get(9),
        r.try_get(8).map_err(unreadable)?,
        marker.public.comment.as_deref(),
    )?;
    settings(pg, &mut plan, &db, me).await?;
    Ok(plan.sql)
}

pub(super) async fn restore(pg: &Postgres, marker: &Marker) -> Result<()> {
    let invalid = || {
        unproven(
            marker,
            "the marker lacks a usable set of replay transaction IDs.",
            &[],
        )
    };
    let writers: BTreeSet<i64> = pg
        .rows(WRITERS, &[&marker.id])
        .await?
        .iter()
        .map(|r| r.get::<_, Option<i64>>(0).ok_or_else(invalid))
        .collect::<Result<_>>()?;
    if writers.is_empty() {
        return Err(invalid());
    }
    let commands = plan(pg, marker, &writers).await?;
    if commands.is_empty() {
        return Ok(());
    }
    if !marker.has_lineage {
        return Err(unproven(
            marker,
            "a legacy marker cannot authorize restoration of changed grants or settings.",
            &[],
        ));
    }
    for command in commands {
        pg.batch(&super::effects::tracked(&command)).await?;
    }
    // PostgreSQL can warn instead of failing a privilege change. Read the
    // actual grantors/options and settings again; never commit partial repair.
    if !plan(pg, marker, &writers).await?.is_empty() {
        return Err(unproven(
            marker,
            "the restored state does not match the marker.",
            &[],
        ));
    }
    super::lineage::verify_restored_principals(pg, marker).await
}

fn privilege_delta(
    privilege: &str,
    target: &str,
    grantee: &str,
    have: Option<bool>,
    want: Option<bool>,
) -> Option<String> {
    if have == want {
        return None;
    }
    Some(match (have, want) {
        (Some(true), Some(false)) => {
            format!("REVOKE GRANT OPTION FOR {privilege} ON {target} FROM {grantee} RESTRICT")
        }
        (_, None) => format!("REVOKE {privilege} ON {target} FROM {grantee} RESTRICT"),
        (_, Some(option)) => format!(
            "GRANT {privilege} ON {target} TO {grantee}{}",
            if option { " WITH GRANT OPTION" } else { "" }
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_acl_operations() {
        let delta = |have, want| privilege_delta("CREATE", "SCHEMA public", "PUBLIC", have, want);
        assert_eq!(
            delta(Some(false), None).as_deref(),
            Some("REVOKE CREATE ON SCHEMA public FROM PUBLIC RESTRICT")
        );
        assert_eq!(
            delta(None, Some(false)).as_deref(),
            Some("GRANT CREATE ON SCHEMA public TO PUBLIC")
        );
        for equal in [None, Some(false), Some(true)] {
            assert!(delta(equal, equal).is_none());
        }
        assert_eq!(
            privilege_delta("CONNECT", "DATABASE db", "reader", Some(false), Some(true)).as_deref(),
            Some("GRANT CONNECT ON DATABASE db TO reader WITH GRANT OPTION")
        );
    }

    #[test]
    fn settings_snapshot_never_coalesces_unreadable_or_duplicate_rows() {
        let row = r#"{"database":12,"role":0,"config":["TimeZone=UTC","application_name=a=b"]}"#;
        assert_eq!(
            baseline(&format!("[{row}]")).unwrap()[&(12, 0)][1],
            "application_name=a=b"
        );
        assert!(baseline(&format!("[{row},{row}]")).is_none());
        for config in [
            "[]",
            "null",
            "[null]",
            r#"["timezone=UTC","TimeZone=GMT"]"#,
            r#"["timezone"]"#,
        ] {
            assert!(baseline(&format!(
                r#"[{{"database":12,"role":0,"config":{config}}}]"#
            ))
            .is_none());
        }
    }

    #[test]
    fn downgrading_a_grant_option_preserves_the_privilege() {
        assert_eq!(
            privilege_delta(
                "USAGE",
                "SCHEMA public",
                "\"reader\"",
                Some(true),
                Some(false)
            ),
            Some("REVOKE GRANT OPTION FOR USAGE ON SCHEMA public FROM \"reader\" RESTRICT".into())
        );
    }
}
