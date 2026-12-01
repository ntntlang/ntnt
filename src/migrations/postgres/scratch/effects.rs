//! A named DROP still removes internal and automatic dependents. Check its
//! actual effect in the writer and its committed inputs in a fresh observer;
//! neither a name nor an ownership/dependency list is a deletion permit.
use super::{unproven, Marker, Postgres, Result};
use std::collections::BTreeSet;

// Catalogs written by the admitted native object removals and restorations.
// No columns containing SQL, credentials, comments or application data leave
// PostgreSQL. A pinned snapshot prevents pruning/reuse of these live CTIDs.
const LOCAL: &[&str] = &[
    "pg_aggregate",
    "pg_amop",
    "pg_amproc",
    "pg_attrdef",
    "pg_attribute",
    "pg_cast",
    "pg_class",
    "pg_collation",
    "pg_constraint",
    "pg_conversion",
    "pg_default_acl",
    "pg_depend",
    "pg_description",
    "pg_enum",
    "pg_event_trigger",
    "pg_extension",
    "pg_foreign_data_wrapper",
    "pg_foreign_server",
    "pg_foreign_table",
    "pg_index",
    "pg_inherits",
    "pg_init_privs",
    "pg_language",
    "pg_largeobject_metadata",
    "pg_namespace",
    "pg_opclass",
    "pg_operator",
    "pg_opfamily",
    "pg_partitioned_table",
    "pg_policy",
    "pg_proc",
    "pg_publication",
    "pg_publication_namespace",
    "pg_publication_rel",
    "pg_range",
    "pg_rewrite",
    "pg_seclabel",
    "pg_sequence",
    "pg_statistic_ext",
    "pg_subscription_rel",
    "pg_transform",
    "pg_trigger",
    "pg_ts_config",
    "pg_ts_config_map",
    "pg_ts_dict",
    "pg_ts_parser",
    "pg_ts_template",
    "pg_type",
];
const SHARED: &[(&str,&str)] = &[
    ("pg_database", "t.oid=$1"),
    ("pg_db_role_setting", "t.setdatabase=$1 OR t.setrole=me.oid"),
    ("pg_shdepend", "t.dbid=$1 OR (t.dbid=0 AND (t.refobjid=me.oid OR (t.classid='pg_database'::regclass AND t.objid=$1)))"),
    ("pg_shdescription", "t.classoid='pg_database'::regclass AND t.objoid=$1"),
];

// A sequence's last value has no usable row writer. A mapping's writer
// cannot be read by the scratch owner. Neither is safe as an implicit drop.
const ADMIT: &str = r#"SELECT NOT pg_is_in_recovery() AND current_user=session_user
 AND d.datdba=r.oid AND NOT (r.rolsuper OR r.rolcreatedb OR r.rolcreaterole OR r.rolreplication)
 AND (NOT r.rolbypassrls OR $2) AND current_setting('track_counts')::bool
 AND NOT EXISTS (SELECT FROM pg_auth_members WHERE member=r.oid)
 AND NOT EXISTS (SELECT s.oid FROM pg_subscription s WHERE s.subdbid=d.oid)
 AND NOT EXISTS (SELECT FROM pg_event_trigger) AND NOT EXISTS (SELECT FROM pg_user_mappings)
 AND NOT EXISTS (SELECT FROM pg_largeobject_metadata)
 AND NOT EXISTS (SELECT FROM pg_class c WHERE c.oid>=16384 AND
    (c.relkind NOT IN ('r','i','v','t','c') OR
     (c.relkind IN ('r','t') AND c.relam <> (SELECT oid FROM pg_am WHERE amname='heap')) OR
     (c.relkind='i' AND c.relam >=16384)))
 FROM pg_database d,pg_roles r WHERE d.oid=$1 AND d.datname=current_database() AND r.rolname=session_user"#;

// PostgreSQL processes SIGHUP between frontend messages. Include the guard
// in the SAME simple-query message as the trusted, generated catalog write:
// zero counters must not conceal writes made while tracking was disabled.
pub(super) fn tracked(sql: &str) -> String {
    format!("SELECT 1 / pg_catalog.current_setting('track_counts')::bool::int; {sql}")
}

// Native DROP deletes external values through the parent's reltoastrelid;
// a TOAST heap is not itself a SQL DML target. If the parent had no updates,
// each vanished version required one delete. Match the *entire* parent delete
// count so an out-of-scope or transient row cannot explain any chunk deletes.
// Chunk counts need not equal row counts: one value can span many chunks.
const UNCLASSIFIED_WRITES: &str = r#"WITH classified AS (
 SELECT oid, reltoastrelid FROM pg_catalog.pg_class
 WHERE relkind='r' AND relnamespace='pg_catalog'::regnamespace AND relname::text=ANY($1::text[])
), removed AS (
 SELECT split_part(v, ':', 1)::oid AS parent, count(*) AS deletes FROM unnest($2::text[]) v GROUP BY 1
)
SELECT NOT current_setting('track_counts')::bool OR EXISTS (
 SELECT FROM pg_catalog.pg_class c WHERE c.relkind IN ('r','t')
 AND NOT EXISTS (SELECT FROM classified p WHERE p.oid=c.oid)
 AND (pg_stat_get_xact_tuples_inserted(c.oid)>0 OR pg_stat_get_xact_tuples_updated(c.oid)>0 OR
      (pg_stat_get_xact_tuples_deleted(c.oid)>0 AND NOT EXISTS (
       SELECT FROM classified p JOIN removed r ON p.oid=r.parent
       WHERE c.relkind='t' AND c.relnamespace='pg_toast'::regnamespace AND p.reltoastrelid=c.oid
       AND pg_stat_get_xact_tuples_updated(p.oid)=0 AND pg_stat_get_xact_tuples_deleted(p.oid)=r.deletes))))"#;

async fn heaps(pg: &Postgres) -> Result<BTreeSet<u32>> {
    Ok(pg
        .rows(
            "SELECT oid FROM pg_catalog.pg_class WHERE relkind='r' AND oid>=16384",
            &[],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

type Versions = BTreeSet<String>;
struct Image {
    all: Versions,
    protected: Versions,
}

fn observation() -> String {
    let parts=LOCAL.iter().map(|name| (*name,"true")).chain(SHARED.iter().copied()).map(|(name,scope)| {
        format!("SELECT t.tableoid::text||':'||t.ctid::text||':'||t.xmin::text AS v, t.xmin::text::bigint AS x FROM pg_catalog.{name} t, me WHERE {scope}")
    }).collect::<Vec<_>>().join(" UNION ALL ");
    format!("WITH me AS (SELECT oid FROM pg_roles WHERE rolname=session_user), rec AS (SELECT (x::text::numeric % 4294967296)::bigint AS x FROM unnest($2::text::xid8[]) x), versions AS MATERIALIZED (SELECT * FROM ({parts}) s LIMIT 150001) SELECT array_agg(v),array_agg(v) FILTER (WHERE NOT EXISTS (SELECT FROM rec WHERE rec.x=versions.x)) FROM versions HAVING count(*) BETWEEN 1 AND 150000")
}

async fn observe(pg: &Postgres, marker: &Marker, xids: &str) -> Result<Image> {
    let rows = pg
        .rows(&observation(), &[&marker.database_oid, &xids])
        .await?;
    let [r] = rows.as_slice() else {
        return Err(unproven(
            marker,
            "the recovery catalog exceeds the inspection bound.",
            &[],
        ));
    };
    Ok(Image {
        all: r.get::<_, Vec<String>>(0).into_iter().collect(),
        protected: r
            .get::<_, Option<Vec<String>>>(1)
            .unwrap_or_default()
            .into_iter()
            .collect(),
    })
}

// A row can disappear from both MVCC images. A zero-length heap cannot
// have contained even a transient row while an ACCESS SHARE lock is held:
// an insert allocates a page, DELETE does not deallocate it, and truncating
// or replacing the heap needs ACCESS EXCLUSIVE. pg_relation_size reads the
// current fork length, not the transaction snapshot or statistics.
pub(in crate::migrations::postgres) async fn check_event_storage(pg: &Postgres) -> Result<()> {
    let empty = pg.rows("SELECT pg_catalog.pg_relation_size('pg_catalog.pg_event_trigger'::pg_catalog.regclass,'main') = 0", &[]).await?[0].get::<_,Option<bool>>(0);
    if empty != Some(true) {
        let mut d=super::Diagnostic::new("DB_SCRATCH_NOT_EMPTY", "Recovery cannot prove that the event trigger catalog stayed empty. No recovery changes were committed.");
        d.next_action="Leave this database and its marker intact. Point scratch at a fresh, dedicated empty database and rerun.".into();
        return Err(d);
    }
    Ok(())
}

pub(super) struct Witness {
    peer: Postgres,
    before: Image,
    xids: String,
    bypass_rls: bool,
    // Pre-existing heaps that were not row-checked must retain their OIDs,
    // even if an extension owns them and RESTRICT drops its members.
    other_heaps: BTreeSet<u32>,
}
impl Witness {
    pub(super) async fn begin(pg: &Postgres, marker: &Marker) -> Result<Self> {
        let refuse = || {
            unproven(
                marker,
                "recovery could not verify the storage, marker lock or independent catalog reader.",
                &[],
            )
        };
        // Keep this explicit transaction lock through both prepare commit paths,
        // including the new marker/schema DDL after the removals were verified.
        pg.batch("LOCK TABLE ONLY pg_catalog.pg_event_trigger IN ACCESS SHARE MODE")
            .await?;
        check_event_storage(pg).await?;
        let bypass_rls = pg.replay.bypass_rls.get().copied().ok_or_else(refuse)?;
        if !pg
            .rows(ADMIT, &[&marker.database_oid, &bypass_rls])
            .await?
            .first()
            .is_some_and(|r| r.get::<_, bool>(0))
        {
            return Err(refuse());
        }
        let lock=pg.rows("SELECT EXISTS (SELECT FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='relation' AND database=$1 AND relation=$2 AND mode IN ('ShareLock','AccessExclusiveLock') AND granted)",&[&marker.database_oid,&marker.table_oid]).await?;
        if !lock[0].get::<_, bool>(0) {
            return Err(refuse());
        }
        let xids = pg.marker_xids().await?.ok_or_else(refuse)?;
        let before = observe(pg, marker, &xids).await?;
        let checked = pg
            .rows(super::LEFTOVER_TABLES, &[])
            .await?
            .iter()
            .filter(|r| r.get::<_, bool>(2))
            .map(|r| r.get::<_, u32>(6))
            .chain(std::iter::once(marker.table_oid))
            .collect::<BTreeSet<_>>();
        let other_heaps = heaps(pg).await?.difference(&checked).copied().collect();
        let (secret, endpoint) = pg.replay.connection.as_ref().ok_or_else(refuse)?;
        let caps = pg.rows("SELECT d.datconnlimit, r.rolconnlimit FROM pg_catalog.pg_database d,pg_catalog.pg_roles r WHERE d.oid=$1 AND r.rolname=session_user", &[&marker.database_oid]).await?;
        let [caps] = caps.as_slice() else {
            return Err(refuse());
        };
        for (idx, scope) in [(0, "database"), (1, "role")] {
            if caps.get::<_, i32>(idx) == 1 {
                return Err(unproven(marker,&format!("the scratch {scope} connection limit is 1; interrupted recovery needs two simultaneous scratch connections (writer and independent reader)."), &[]));
            }
        }
        let peer = Postgres::connect(secret, endpoint).await.map_err(|_| unproven(marker,"the independent reader could not connect; interrupted recovery needs two available scratch connections, including capacity under the database, role and server limits.", &[]))?;
        // Physical clones can share a system identifier. The observer must
        // see a fresh challenge in this writer's actual primary lock manager.
        let (a, b) = (rand::random::<i32>(), rand::random::<i32>());
        let pid: i32 = pg
            .rows(
                "SELECT pg_backend_pid(),pg_advisory_xact_lock($1,$2)",
                &[&a, &b],
            )
            .await?[0]
            .get(0);
        let same=peer.rows("SELECT current_setting('transaction_read_only')='on' AND NOT pg_is_in_recovery() AND EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND classid=$1 AND objid=$2 AND objsubid=2 AND database=$3 AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND pid=$4 AND pid<>pg_backend_pid() AND granted)",&[&(a as u32),&(b as u32),&marker.database_oid,&pid]).await?;
        if !same[0].get::<_, bool>(0) {
            return Err(refuse());
        }
        Ok(Self {
            peer,
            before,
            xids,
            bypass_rls,
            other_heaps,
        })
    }
    pub(super) async fn verify(self, pg: &Postgres, marker: &Marker) -> Result<()> {
        // After the last removal, the peer still sees its committed inputs.
        // It must never open a user heap: the writer holds its DROP lock.
        self.peer.begin_readonly().await?;
        if !self
            .peer
            .rows(ADMIT, &[&marker.database_oid, &self.bypass_rls])
            .await?
            .first()
            .is_some_and(|r| r.get::<_, bool>(0))
        {
            return Err(unproven(
                marker,
                "the committed storage no longer matches the recovery proof.",
                &[],
            ));
        }
        let committed = observe(&self.peer, marker, &self.xids).await?;
        let result = observe(pg, marker, &self.xids).await?;
        let classified: Vec<_> = LOCAL
            .iter()
            .copied()
            .chain(SHARED.iter().map(|s| s.0))
            .collect();
        let removed: Vec<_> = self.before.all.difference(&result.all).collect();
        if pg
            .rows(UNCLASSIFIED_WRITES, &[&classified, &removed])
            .await?[0]
            .get::<_, bool>(0)
            || !self.other_heaps.is_subset(&heaps(pg).await?)
            || committed.all != self.before.all
            || !self.before.protected.is_subset(&result.all)
        {
            return Err(unproven(marker,"the committed catalogs changed or a named removal affected an unproven catalog version.",&[]));
        }
        Ok(())
    }
}
