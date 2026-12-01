//! Named removal for interrupted recovery, not a test of replay provenance.
//! Even RESTRICT removes internal and automatic dependents. The caller must
//! prove those effects too, keep the checked heap rows locked, exclude DDL
//! hooks, and bind the proof to the actual removals before committing.

use super::super::{bounded, Postgres};
use super::{declared_owned, Diagnostic, Marker, Result};
use std::collections::{BTreeSet, HashMap};
use tokio_postgres::error::SqlState;

// pg_shdepend supplies candidate roots, never authority. Keep an unmatched
// root as a NULL statement: adding a new object class must not silently make
// recovery partial. Never enumerate ACLs as targets. Declared extension
// schemas are preserved by address, not by excluding everything in them.
const MANIFEST: &str = concat!(
    "WITH RECURSIVE ",
    declared_objects!(),
    r#",
roots(classid, objid) AS (
  SELECT s.classid, s.objid FROM pg_catalog.pg_shdepend s
  WHERE s.dbid=(SELECT oid FROM pg_catalog.pg_database WHERE datname=pg_catalog.current_database())
    AND s.refclassid='pg_catalog.pg_authid'::pg_catalog.regclass
    AND s.refobjid=(SELECT oid FROM pg_catalog.pg_roles WHERE rolname=session_user)
    AND s.deptype='o' AND s.objsubid=0
    AND NOT (s.classid='pg_catalog.pg_namespace'::pg_catalog.regclass AND s.objid=$1)
    AND NOT EXISTS (SELECT FROM declared d WHERE (d.classid,d.objid)=(s.classid,s.objid))),
relations AS (
  SELECT c.tableoid AS classid, c.oid, c.relkind, n.nspname, c.relname, n.oid AS nsp
  FROM pg_catalog.pg_class c JOIN roots r ON (r.classid,r.objid)=(c.tableoid,c.oid)
  JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
  WHERE c.relpersistence='p' AND (c.relkind='v' OR (c.relkind='r' AND c.relam=(SELECT oid FROM pg_catalog.pg_am WHERE amname='heap')))
    AND NOT EXISTS (SELECT FROM pg_catalog.pg_inherits i WHERE c.oid IN (i.inhrelid,i.inhparent))),
named(classid, objid, phase, ddl) AS (
  SELECT c.classid, c.oid,
    CASE WHEN c.relkind='r' AND c.oid=$3 AND c.nsp=$4 AND c.nspname='_ntnt_replay' AND c.relname='replay_v1' THEN 90
         WHEN c.relkind='v' THEN 10 ELSE 20 END,
    CASE c.relkind WHEN 'r' THEN pg_catalog.format('DROP TABLE %I.%I RESTRICT', c.nspname,c.relname)
                   WHEN 'v' THEN pg_catalog.format('DROP VIEW %I.%I RESTRICT', c.nspname,c.relname) END
  FROM relations c
  UNION ALL SELECT p.tableoid, p.oid, 30, pg_catalog.format('DROP %s %I.%I(%s) RESTRICT',
    CASE WHEN p.prokind='p' THEN 'PROCEDURE' ELSE 'FUNCTION' END, n.nspname,p.proname,pg_catalog.oidvectortypes(p.proargtypes))
    FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace WHERE p.prokind IN ('p','f','w')
  UNION ALL SELECT t.tableoid, t.oid, 40, pg_catalog.format('DROP %s %I.%I RESTRICT',
    CASE WHEN t.typtype='d' THEN 'DOMAIN' ELSE 'TYPE' END, n.nspname,t.typname)
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid=t.typnamespace WHERE t.typtype IN ('e','d','c','r')
  UNION ALL SELECT e.tableoid, e.oid, 50, pg_catalog.format('DROP EXTENSION %I RESTRICT', e.extname)
    FROM pg_catalog.pg_extension e WHERE NOT EXISTS (
      SELECT FROM pg_catalog.pg_depend m WHERE m.refclassid=e.tableoid AND m.refobjid=e.oid
      AND m.deptype='e' AND m.classid NOT IN (SELECT cls.oid FROM pg_catalog.pg_class cls
        WHERE cls.relnamespace='pg_catalog'::pg_catalog.regnamespace AND cls.relname IN
          ('pg_type','pg_proc','pg_cast','pg_operator','pg_opclass','pg_opfamily','pg_class',
           'pg_amop','pg_amproc','pg_constraint','pg_trigger','pg_rewrite','pg_transform',
           'pg_ts_config','pg_ts_dict','pg_collation','pg_conversion')))
  UNION ALL SELECT s.tableoid, s.oid, 50, pg_catalog.format('DROP SERVER %I RESTRICT', s.srvname) FROM pg_catalog.pg_foreign_server s
  UNION ALL SELECT n.tableoid, n.oid, CASE WHEN n.oid=$4 AND n.nspname='_ntnt_replay' THEN 91 ELSE 60 END,
    pg_catalog.format('DROP SCHEMA %I RESTRICT', n.nspname) FROM pg_catalog.pg_namespace n),
commands(phase, classid, objid, ddl) AS (
  SELECT k.phase, r.classid, r.objid, k.ddl FROM roots r LEFT JOIN named k USING (classid,objid)
  UNION ALL SELECT 1, t.tableoid, t.oid, pg_catalog.format('DROP TRIGGER %I ON %I.%I RESTRICT', t.tgname,c.nspname,c.relname)
    FROM relations c JOIN pg_catalog.pg_trigger t ON t.tgrelid=c.oid WHERE NOT t.tgisinternal
  UNION ALL SELECT 1, p.tableoid, p.oid, pg_catalog.format('DROP POLICY %I ON %I.%I RESTRICT', p.polname,c.nspname,c.relname)
    FROM relations c JOIN pg_catalog.pg_policy p ON p.polrelid=c.oid)
SELECT phase, ddl, objid FROM commands c
WHERE NOT EXISTS (SELECT FROM declared d WHERE (d.classid,d.objid)=(c.classid,c.objid))
ORDER BY phase NULLS FIRST, classid, objid LIMIT 10001"#
);

// A view's dependencies belong to its rewrite rules. Collapse per-column
// references and ignore the rule's dependency on its own view. Both endpoints
// must already be named drops; edges never add targets.
const VIEW_DEPENDENCIES: &str = r#"WITH views AS (SELECT pg_catalog.unnest($1::pg_catalog.oid[]) AS oid)
SELECT DISTINCT r.ev_class, d.refobjid
FROM views v JOIN pg_catalog.pg_rewrite r ON r.ev_class=v.oid
JOIN pg_catalog.pg_depend d ON d.classid=r.tableoid AND d.objid=r.oid
JOIN views p ON p.oid=d.refobjid
WHERE d.refclassid='pg_catalog.pg_class'::pg_catalog.regclass AND d.deptype='n'
  AND d.refobjid<>r.ev_class LIMIT 150001"#;

// Mappings for PUBLIC have no owner edge. DROP USER MAPPING has no RESTRICT
// form, and even an owner cannot use the public view to prove tuple writers.
// Refuse without fetching mapping options. Standalone casts likewise have no
// owner edge; only extension-member casts are handled (with their extension).
const UNSUPPORTED: &str = r#"SELECT EXISTS (SELECT FROM pg_catalog.pg_user_mappings)
 OR EXISTS (SELECT FROM pg_catalog.pg_cast c WHERE c.oid>=16384 AND NOT EXISTS
   (SELECT FROM pg_catalog.pg_depend d WHERE d.classid=c.tableoid AND d.objid=c.oid
     AND d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e'))
 OR EXISTS (SELECT FROM pg_catalog.pg_event_trigger)"#;

fn refuse(reason: &'static str) -> Diagnostic {
    let mut d = Diagnostic::new("DB_SCRATCH_NOT_EMPTY", reason);
    d.next_action = "Leave this database and its marker intact. Point scratch at a fresh, dedicated empty database and rerun.".into();
    d
}

struct Manifest {
    objects: Vec<String>,
    marker: [String; 2],
}

#[derive(Default)]
struct View {
    ddl: String,
    prerequisites: Vec<u32>,
    dependents: usize,
}

fn order_views(
    mut views: HashMap<u32, View>,
    edges: impl Iterator<Item = (u32, u32)>,
) -> Result<Vec<String>> {
    for (dependent, prerequisite) in edges {
        let unknown = || refuse("A view dependency is missing from the scratch removal manifest.");
        views
            .get_mut(&dependent)
            .ok_or_else(unknown)?
            .prerequisites
            .push(prerequisite);
        views.get_mut(&prerequisite).ok_or_else(unknown)?.dependents += 1;
    }
    // Break ties by OID, but release a prerequisite only after its last dependent.
    let mut ready: BTreeSet<_> = views
        .iter()
        .filter_map(|(&oid, v)| (v.dependents == 0).then_some(oid))
        .collect();
    let mut ordered = Vec::with_capacity(views.len());
    while let Some(oid) = ready.pop_first() {
        let view = views.remove(&oid).expect("ready view in manifest");
        ordered.push(view.ddl);
        for oid in view.prerequisites {
            let prerequisite = views.get_mut(&oid).expect("prerequisite still pending");
            prerequisite.dependents -= 1;
            if prerequisite.dependents == 0 {
                ready.insert(oid);
            }
        }
    }
    if !views.is_empty() {
        return Err(refuse(
            "A cycle prevents completing the named scratch view removals with RESTRICT.",
        ));
    }
    Ok(ordered)
}

async fn manifest(pg: &Postgres, marker: &Marker) -> Result<Manifest> {
    if pg.rows(UNSUPPORTED, &[]).await?[0].get::<_, bool>(0) {
        return Err(refuse("Named scratch recovery does not support user mappings, standalone casts or event triggers."));
    }
    let declared: &[String] = &pg.extensions;
    let rows = pg
        .rows(
            MANIFEST,
            &[
                &marker.public.oid,
                &declared,
                &marker.table_oid,
                &marker.schema_oid,
            ],
        )
        .await?;
    if rows.len() > 10000 {
        return Err(refuse(
            "The complete scratch removal manifest exceeds the supported bound.",
        ));
    }
    let mut objects = Vec::new();
    let mut views = HashMap::new();
    let mut after_views = Vec::new();
    let mut table = None;
    let mut schema = None;
    for row in rows {
        let Some(ddl) = row.get::<_, Option<String>>(1) else {
            return Err(refuse(
                "A scratch object has no supported named RESTRICT removal.",
            ));
        };
        match row.get::<_, i32>(0) {
            90 if table.is_none() => table = Some(ddl),
            91 if schema.is_none() => schema = Some(ddl),
            1 => objects.push(ddl),
            10 => {
                let view = View {
                    ddl,
                    ..View::default()
                };
                if views.insert(row.get::<_, u32>(2), view).is_some() {
                    return Err(refuse("The scratch removal manifest is ambiguous."));
                }
            }
            20 | 30 | 40 | 50 | 60 => after_views.push(ddl),
            _ => return Err(refuse("The scratch removal manifest is ambiguous.")),
        }
    }
    let (Some(table), Some(schema)) = (table, schema) else {
        return Err(refuse(
            "The verified replay marker is missing from the scratch removal manifest.",
        ));
    };
    if !views.is_empty() {
        let oids: Vec<_> = views.keys().copied().collect();
        let edges = pg.rows(VIEW_DEPENDENCIES, &[&oids]).await?;
        // The effect witness already caps all catalog versions at 150,000.
        if edges.len() > 150_000 {
            return Err(refuse(
                "The scratch view dependencies exceed the supported bound.",
            ));
        }
        objects.extend(order_views(
            views,
            edges.iter().map(|r| (r.get(0), r.get(1))),
        )?);
    }
    objects.append(&mut after_views);
    Ok(Manifest {
        objects,
        marker: [table, schema],
    })
}

// No IF EXISTS: an absent named target is not a successful removal. Use the
// guarded, generated command and classify the native SQLSTATE
// before the adapter suppresses server payloads. No other error is retried.
async fn drop_one(pg: &Postgres, ddl: &str) -> Result<bool> {
    pg.batch("SAVEPOINT ntnt_named_object").await?;
    let removed = bounded(async {
        match pg.client.batch_execute(&super::effects::tracked(ddl)).await {
            Ok(_) => Ok(true),
            Err(e) if e.code() == Some(&SqlState::DEPENDENT_OBJECTS_STILL_EXIST) => Ok(false),
            Err(e) => Err(e),
        }
    })
    .await?;
    if !removed {
        pg.batch("ROLLBACK TO SAVEPOINT ntnt_named_object").await?;
    }
    pg.batch("RELEASE SAVEPOINT ntnt_named_object").await?;
    Ok(removed)
}

async fn execute(pg: &Postgres, manifest: Manifest) -> Result<()> {
    let mut pending = manifest.objects;
    while !pending.is_empty() {
        let before = pending.len();
        let mut blocked = Vec::new();
        for ddl in pending {
            if !drop_one(pg, &ddl).await? {
                blocked.push(ddl);
            }
        }
        if blocked.len() == before {
            return Err(refuse(
                "A dependency prevents completing the named scratch removals with RESTRICT.",
            ));
        }
        pending = blocked;
    }
    for ddl in manifest.marker {
        if !drop_one(pg, &ddl).await? {
            return Err(refuse(
                "A dependency prevents removing the replay marker with RESTRICT.",
            ));
        }
    }
    Ok(())
}

/// Inside the caller's proven recovery transaction (search_path=pg_catalog).
/// Never commit here or refresh the list on retry. On cancellation, failed
/// rollback or failed post-removal witness the caller must abort the transaction.
pub(super) async fn remove(pg: &Postgres, marker: &Marker) -> Result<()> {
    let manifest = manifest(pg, marker).await?;
    pg.batch("SAVEPOINT ntnt_named_removals").await?;
    let result = execute(pg, manifest).await;
    if result.is_err() {
        pg.batch("ROLLBACK TO SAVEPOINT ntnt_named_removals")
            .await?;
    }
    pg.batch("RELEASE SAVEPOINT ntnt_named_removals").await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn views(oids: impl IntoIterator<Item = u32>) -> HashMap<u32, View> {
        oids.into_iter()
            .map(|oid| {
                (
                    oid,
                    View {
                        ddl: oid.to_string(),
                        ..View::default()
                    },
                )
            })
            .collect()
    }

    #[test]
    fn view_chain_has_one_dependent_first_command_per_view() {
        let n = 10_000;
        let edges = (1..n).map(|v| (v, v - 1));
        let order = order_views(views(0..n), edges).unwrap();
        assert!(order.into_iter().eq((0..n).rev().map(|v| v.to_string())));
    }

    #[test]
    fn diamond_releases_the_shared_view_only_after_both_readers() {
        // CREATE OR REPLACE can point an older view at a newer view. Neither
        // ascending nor descending OID order suffices for this diamond.
        let edges = [(3, 2), (1, 4), (4, 2), (1, 3)];
        assert_eq!(
            order_views(views(1..=4), edges.into_iter()).unwrap(),
            ["1", "3", "4", "2"]
        );
    }

    #[test]
    fn cyclic_or_unknown_view_dependencies_return_no_partial_order() {
        // View 3 is independent and can be scheduled even with a cycle.
        for edges in [vec![(1, 2), (2, 1)], vec![(4, 2)], vec![(2, 4)]] {
            let err = order_views(views(1..=3), edges.into_iter()).unwrap_err();
            assert_eq!(err.code, "DB_SCRATCH_NOT_EMPTY");
        }
    }
}
