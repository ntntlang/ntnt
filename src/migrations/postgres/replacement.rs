use super::*;
use crate::migrations::replacement::{Heap, Replacement};

impl Postgres {
    /// DROP RESTRICT still drops automatic dependents. Admit only the native
    /// ownership edges for a plain column index, either directly to its heap
    /// or through its local primary/unique constraint. Check both ends: an
    /// independent object can depend on the index rather than on the heap.
    pub(in crate::migrations) async fn reviewable_heap(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Option<Heap>> {
        let rows = self.rows(r#"
WITH heap AS (
 SELECT c.*,quote_ident(n.nspname) AS ns FROM pg_catalog.pg_class c
 JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
 WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind='r' AND NOT c.relispartition
), indexes AS (
 SELECT i.*,x.relkind,x.relname,x.relam,x.relispartition FROM pg_catalog.pg_index i
 JOIN pg_catalog.pg_class x ON x.oid=i.indexrelid WHERE i.indrelid IN (SELECT oid FROM heap)
), keys AS (
 SELECT k.oid,k.conindid FROM pg_catalog.pg_constraint k JOIN indexes i ON i.indexrelid=k.conindid
 WHERE k.conrelid=i.indrelid AND k.contype IN ('p','u') AND k.conislocal AND k.conparentid=0
), parts(classid,objid) AS (
 SELECT 'pg_class'::regclass,indexrelid FROM indexes UNION ALL SELECT 'pg_constraint'::regclass,oid FROM keys
), edges(classid,objid,refclassid,refobjid,deptype) AS (
 SELECT 'pg_class'::regclass,indexrelid,'pg_class'::regclass,indrelid,'a'::"char" FROM indexes UNION ALL
 SELECT 'pg_class'::regclass,conindid,'pg_constraint'::regclass,oid,'i' FROM keys UNION ALL
 SELECT 'pg_constraint'::regclass,k.oid,'pg_class'::regclass,c.oid,'a' FROM keys k, heap c
)
SELECT c.oid,c.ns||'.relation:'||c.relname,
       c.ns||'.column:'||quote_ident(c.relname)||'.', c.ns||'.constraint:'||quote_ident(c.relname)||'.',
       ARRAY(SELECT c.ns||kind||i.relname FROM indexes i CROSS JOIN (VALUES ('.index:'),('.relation:')) v(kind)),
       (SELECT jsonb_object_agg(k.conname,encode(sha256(textsend(d.description)),'hex'))
        FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_description d
          ON d.classoid='pg_constraint'::regclass AND d.objoid=k.oid AND d.objsubid=0
        WHERE k.conrelid=c.oid)
FROM heap c
WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_inherits i WHERE c.oid IN (i.inhrelid,i.inhparent))
AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend d WHERE d.classid='pg_class'::regclass AND d.objid=c.oid AND d.deptype IN ('e','x'))
-- Preserve the heap-only exceptions. Any other edge into the heap, or in
-- either direction at an index/key, must be one of the ownership edges above.
AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend d WHERE (
   (d.classid,d.objid) IN (SELECT * FROM parts) OR (d.refclassid,d.refobjid) IN (SELECT * FROM parts) OR
   (d.refclassid='pg_class'::regclass AND d.refobjid=c.oid AND NOT (
    (d.classid='pg_type'::regclass AND d.objid=c.reltype AND d.deptype='i') OR
    (d.classid='pg_class'::regclass AND d.objid=c.reltoastrelid AND d.deptype='i') OR
    (d.classid='pg_attrdef'::regclass AND EXISTS (SELECT FROM pg_catalog.pg_attrdef a WHERE a.oid=d.objid AND a.adrelid=c.oid)) OR
    (d.classid='pg_constraint'::regclass AND EXISTS (SELECT FROM pg_catalog.pg_constraint k WHERE k.oid=d.objid AND k.conrelid=c.oid AND k.contype IN ('c','n'))))))
 AND (d.classid,d.objid,d.refclassid,d.refobjid,d.deptype) NOT IN (SELECT * FROM edges))
AND NOT EXISTS (SELECT FROM indexes i WHERE i.relkind<>'i' OR i.relispartition
    OR i.relam<>(SELECT oid FROM pg_catalog.pg_am WHERE amname='btree') OR i.indexprs IS NOT NULL OR i.indpred IS NOT NULL
    OR NOT (i.indisvalid AND i.indisready AND i.indislive AND i.indimmediate) OR i.indisexclusion)
"#, &[&schema,&table]).await?;
        Ok(rows.first().map(|r| Heap {
            oid: r.get(0),
            object: r.get(1),
            columns: r.get(2),
            constraints: r.get(3),
            index_keys: r.get::<_, Vec<String>>(4).into_iter().collect(),
            constraint_comments: r.get(5),
        }))
    }

    pub(in crate::migrations) async fn lock_replacement(&self, e: &Replacement) -> Result<u32> {
        let stale = || {
            Diagnostic::new("DB_PLAN_STALE","The reviewed outside table is absent, changed, or has dependencies the plan did not cover.")
        };
        let name = format!("{}.{}", quote(&e.schema), quote(&e.table));
        let lock = format!("LOCK TABLE ONLY {name} IN ACCESS EXCLUSIVE MODE");
        bounded_classified(IO_TIMEOUT, self.client.batch_execute(&lock), |err| {
            matches!(err.code()?.code(), "42P01" | "3F000" | "42809").then(stale)
        })
        .await?;
        self.rows("SELECT to_regclass($1)::oid", &[&name]).await?[0]
            .get::<_, Option<u32>>(0)
            .ok_or_else(stale)
    }

    /// After DROP the observer can still read the committed old catalog tuples
    /// without opening the deleted relations. Require the writer's DROP locks
    /// on *all* those relations, and compare tuple versions across eligibility,
    /// the definition/ACL read and deletion. No tuple identity is plan evidence.
    pub(in crate::migrations) async fn heap_versions(
        &self,
        oid: u32,
        writer: Option<i32>,
    ) -> Result<(i32, Vec<String>)> {
        self.rows(
            r#"WITH rels(oid) AS (
 SELECT oid FROM pg_catalog.pg_class WHERE oid=$1 UNION ALL SELECT indexrelid FROM pg_catalog.pg_index WHERE indrelid=$1
), objects(classid,objid) AS (
 SELECT 'pg_class'::regclass,oid FROM rels UNION ALL
 SELECT 'pg_constraint'::regclass,oid FROM pg_catalog.pg_constraint WHERE conrelid=$1 UNION ALL
 SELECT 'pg_attrdef'::regclass,oid FROM pg_catalog.pg_attrdef WHERE adrelid=$1
), versions AS (
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_class WHERE oid IN (SELECT oid FROM rels) UNION ALL
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_attribute WHERE attrelid IN (SELECT oid FROM rels) UNION ALL
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_index WHERE indrelid=$1 UNION ALL
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_constraint WHERE conrelid=$1 UNION ALL
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_attrdef WHERE adrelid=$1 UNION ALL
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_description WHERE (classoid,objoid) IN (SELECT * FROM objects) UNION ALL
 SELECT tableoid,ctid,xmin FROM pg_catalog.pg_depend WHERE (classid,objid) IN (SELECT * FROM objects) OR (refclassid,refobjid) IN (SELECT * FROM objects)
)
SELECT pg_backend_pid(),ARRAY(SELECT format('%s:%s:%s',tableoid,ctid,xmin) FROM versions ORDER BY tableoid,ctid)
WHERE NOT pg_is_in_recovery() AND $1 IN (SELECT oid FROM rels)
AND NOT EXISTS (SELECT FROM rels r WHERE (r.oid=$1 OR $2::int IS NOT NULL) AND NOT EXISTS (
 SELECT FROM pg_catalog.pg_locks WHERE locktype='relation' AND relation=r.oid
 AND database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=current_database())
 AND pid=coalesce($2, pg_backend_pid()) AND granted AND mode='AccessExclusiveLock'))"#,
            &[&oid, &writer],
        )
        .await?
        .first()
        .map(|r| (r.get(0), r.get(1)))
        .ok_or_else(|| {
            Diagnostic::new(
                "DB_PLAN_STALE",
                "Could not confirm the locked outside table's catalog versions.",
            )
        })
    }

    /// A concurrent schema rename must not redirect the authored DROP to a
    /// different same-named heap. The locked relation must actually be gone.
    pub(in crate::migrations) async fn confirm_replaced(&self, oid: u32) -> Result<()> {
        if !self
            .rows("SELECT FROM pg_catalog.pg_class WHERE oid=$1", &[&oid])
            .await?
            .is_empty()
        {
            return Err(Diagnostic::new(
                "DB_PLAN_STALE",
                "The migration did not replace the locked outside table.",
            ));
        }
        Ok(())
    }
}
