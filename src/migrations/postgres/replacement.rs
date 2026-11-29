use super::*;
use crate::migrations::replacement::{Heap, Replacement};

impl Postgres {
    /// DROP RESTRICT still silently drops automatic dependents. Do not review
    /// anything the heap lock and catalog cannot account for (e.g. an owned
    /// sequence, partition, publication member, or independently mutable index).
    pub(in crate::migrations) async fn reviewable_heap(
        &self,
        schema: &str,
        table: &str,
        require_lock: bool,
    ) -> Result<Option<Heap>> {
        Ok(self.rows(r#"SELECT c.oid,quote_ident(n.nspname)||'.relation:'||c.relname,
       quote_ident(n.nspname)||'.column:'||quote_ident(c.relname)||'.',
       quote_ident(n.nspname)||'.constraint:'||quote_ident(c.relname)||'.'
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind='r' AND NOT c.relispartition
AND (NOT $3 OR EXISTS (SELECT FROM pg_catalog.pg_locks WHERE pid=pg_backend_pid() AND locktype='relation' AND relation=c.oid AND mode='AccessExclusiveLock' AND granted))
AND NOT EXISTS (SELECT FROM pg_catalog.pg_inherits i WHERE c.oid IN (i.inhrelid,i.inhparent))
AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend d WHERE d.classid='pg_class'::regclass AND d.objid=c.oid AND d.deptype IN ('e','x'))
AND NOT EXISTS (SELECT FROM pg_catalog.pg_depend d WHERE d.refclassid='pg_class'::regclass AND d.refobjid=c.oid AND NOT (
    (d.classid='pg_type'::regclass AND d.objid=c.reltype AND d.deptype='i') OR
    (d.classid='pg_class'::regclass AND d.objid=c.reltoastrelid AND d.deptype='i') OR
    (d.classid='pg_attrdef'::regclass AND EXISTS (SELECT FROM pg_catalog.pg_attrdef a WHERE a.oid=d.objid AND a.adrelid=c.oid)) OR
    (d.classid='pg_constraint'::regclass AND EXISTS (SELECT FROM pg_catalog.pg_constraint k WHERE k.oid=d.objid AND k.conrelid=c.oid AND k.contype IN ('c','n')))))"#, &[&schema,&table,&require_lock]).await?.first().map(|r|Heap{oid:r.get(0),object:r.get(1),columns:r.get(2),constraints:r.get(3)}))
    }
    pub(in crate::migrations) async fn lock_replacement(&self, e: &Replacement) -> Result<Heap> {
        let stale = || {
            Diagnostic::new("DB_PLAN_STALE","The reviewed outside table is absent, changed, or has dependencies the plan did not cover.")
        };
        let lock = format!(
            "LOCK TABLE ONLY {}.{} IN ACCESS EXCLUSIVE MODE",
            quote(&e.schema),
            quote(&e.table)
        );
        bounded_classified(IO_TIMEOUT, self.client.batch_execute(&lock), |err| {
            matches!(err.code()?.code(), "42P01" | "3F000" | "42809").then(stale)
        })
        .await?;
        self.reviewable_heap(&e.schema, &e.table, true)
            .await?
            .filter(|h| h.object == e.object)
            .ok_or_else(stale)
    }

    /// GRANT does not acquire a lock on the heap, even for column ACLs. Pin
    /// the catalog tuple versions across the locked before-read and DROP.
    /// After DROP an independent snapshot still sees the committed old rows;
    /// their deletion now excludes even an ACL update until commit. Never
    /// use a tuple version as a substitute for the reviewed catalog digest.
    pub(in crate::migrations) async fn heap_versions(
        &self,
        oid: u32,
        writer: Option<i32>,
    ) -> Result<(i32, Vec<String>)> {
        self.rows(
            r#"SELECT pg_backend_pid(), ARRAY[c.xmin::text] || ARRAY(
 SELECT a.xmin::text FROM pg_catalog.pg_attribute a WHERE a.attrelid=c.oid ORDER BY a.attnum)
FROM pg_catalog.pg_class c WHERE c.oid=$1 AND NOT pg_is_in_recovery()
AND EXISTS (SELECT FROM pg_catalog.pg_locks WHERE locktype='relation' AND relation=c.oid
 AND database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=current_database())
 AND pid=coalesce($2, pg_backend_pid()) AND granted AND mode='AccessExclusiveLock')"#,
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
