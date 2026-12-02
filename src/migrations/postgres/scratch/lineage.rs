//! A tuple's last writer is not the author of every grant or setting in it.
//! Seal the committed *input* to each changed replay image, not just its
//! output. This is optional evidence for interrupted recovery, never a permit
//! for a broader cleanup or a substitute for the final native-effects check.

use super::{unproven, Marker, Postgres, Result};

// Only explicit ACLs on user objects take space in the image. Creating a
// plain heap, index or column does not need a second connection. Include
// implicit dependents and extension members regardless of their owner.
const OBJECT_ACLS: &str = r#"
 SELECT tableoid, oid, 0, xmin, relowner, relacl FROM pg_catalog.pg_class WHERE oid>=16384 AND relacl IS NOT NULL
 UNION ALL SELECT tableoid, attrelid, attnum, xmin, 0, attacl FROM pg_catalog.pg_attribute WHERE attrelid>=16384 AND attacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, typowner, typacl FROM pg_catalog.pg_type WHERE oid>=16384 AND typacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, proowner, proacl FROM pg_catalog.pg_proc WHERE oid>=16384 AND proacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, nspowner, nspacl FROM pg_catalog.pg_namespace WHERE oid>=16384 AND nspname<>'public' AND nspacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, srvowner, srvacl FROM pg_catalog.pg_foreign_server WHERE srvacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, fdwowner, fdwacl FROM pg_catalog.pg_foreign_data_wrapper WHERE oid>=16384 AND fdwacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, lanowner, lanacl FROM pg_catalog.pg_language WHERE oid>=16384 AND lanacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, lomowner, lomacl FROM pg_catalog.pg_largeobject_metadata WHERE lomacl IS NOT NULL
 UNION ALL SELECT tableoid, oid, 0, xmin, defaclrole, defaclacl FROM pg_catalog.pg_default_acl"#;

// aclitem's text format contains role *names*. Hash actual numeric grantor
// and grantee OIDs, including PUBLIC (0), and each individual grant bit.
const GRANTS: &str = r#"ARRAY(SELECT pg_catalog.jsonb_build_array(g.grantor, g.grantee, g.privilege_type, g.is_grantable)
 FROM pg_catalog.aclexplode(a.acl) g ORDER BY g.grantor, g.grantee, g.privilege_type COLLATE "C", g.is_grantable)"#;

fn image_query(columns: &str) -> String {
    format!(
        r#"WITH db AS (SELECT oid, datdba, datacl, datconnlimit, xmin, tableoid FROM pg_catalog.pg_database WHERE datname=pg_catalog.current_database()),
 pub AS (SELECT oid, nspowner, nspacl, xmin, tableoid FROM pg_catalog.pg_namespace WHERE nspname='public'),
 a(class, id, sub, x, owner, acl) AS (
 {OBJECT_ACLS}
 UNION ALL SELECT tableoid, oid, 0, xmin, datdba, datacl FROM db
 UNION ALL SELECT tableoid, oid, 0, xmin, nspowner, nspacl FROM pub),
 parts(h) AS (
 SELECT CASE WHEN coalesce(pg_catalog.cardinality(a.acl),0)<=128 THEN pg_catalog.sha256(pg_catalog.jsonb_send(
 pg_catalog.jsonb_build_array('acl', a.class, a.id, a.sub, a.x, a.owner, a.acl IS NULL, {GRANTS}))) END FROM a
 UNION ALL SELECT pg_catalog.sha256(pg_catalog.jsonb_send(pg_catalog.jsonb_build_array('limit', oid, datconnlimit))) FROM db
 UNION ALL SELECT CASE WHEN pg_catalog.cardinality(setconfig)<=128 AND NOT EXISTS (SELECT FROM pg_catalog.unnest(setconfig) e WHERE pg_catalog.octet_length(e)>8192)
 THEN pg_catalog.sha256(pg_catalog.jsonb_send(pg_catalog.jsonb_build_array('setting', setdatabase, setrole, xmin, setconfig))) END
 FROM pg_catalog.pg_db_role_setting WHERE setdatabase=(SELECT oid FROM db) OR setrole=(SELECT oid FROM pg_catalog.pg_roles WHERE rolname=session_user)
 UNION ALL SELECT CASE WHEN pg_catalog.octet_length(description)<=65536 THEN pg_catalog.sha256(pg_catalog.jsonb_send(pg_catalog.jsonb_build_array('db-comment', objoid, xmin, description))) END
 FROM pg_catalog.pg_shdescription WHERE classoid='pg_catalog.pg_database'::pg_catalog.regclass AND objoid=(SELECT oid FROM db)
 UNION ALL SELECT CASE WHEN pg_catalog.octet_length(description)<=65536 THEN pg_catalog.sha256(pg_catalog.jsonb_send(pg_catalog.jsonb_build_array('schema-comment', objoid, xmin, description))) END
 FROM pg_catalog.pg_description WHERE classoid='pg_catalog.pg_namespace'::pg_catalog.regclass AND objoid=(SELECT oid FROM pub) AND objsubid=0
 LIMIT 4097),
 image AS (SELECT CASE WHEN count(*) BETWEEN 1 AND 4096 AND count(*)=count(h) THEN
 pg_catalog.encode(pg_catalog.sha256(pg_catalog.string_agg(h,''::bytea ORDER BY h)),'hex') END AS digest FROM parts)
 SELECT {columns} FROM image"#
    )
}

// The other half of the checkpoint never advances. At creation take it from
// live ACLs. At recovery, require the marker's serialized ACLs to resolve to
// precisely those same roles before any use of their old names. No password
// catalogs or prior setting values are needed for this identity check.
async fn principals(pg: &Postgres, from_marker: bool) -> Result<Option<String>> {
    let pairs = if from_marker {
        "SELECT 'db', d.datdba, m.database_acl::pg_catalog.aclitem[] FROM pg_catalog.pg_database d, ONLY _ntnt_replay.replay_v1 m WHERE d.oid=m.database_oid
         UNION ALL SELECT 'public', r.oid, m.public_acl::pg_catalog.aclitem[] FROM pg_catalog.pg_roles r, ONLY _ntnt_replay.replay_v1 m WHERE r.rolname::text=m.public_owner"
    } else {
        "SELECT 'db', datdba, datacl FROM pg_catalog.pg_database WHERE datname=pg_catalog.current_database()
         UNION ALL SELECT 'public', nspowner, nspacl FROM pg_catalog.pg_namespace WHERE nspname='public'"
    };
    let sql = format!("WITH p(tag,owner,acl) AS ({pairs}), a AS (SELECT tag,owner,coalesce(acl,pg_catalog.acldefault(CASE WHEN tag='db' THEN 'd'::pg_catalog.\"char\" ELSE 'n'::pg_catalog.\"char\" END,owner)) AS acl FROM p), parts AS (SELECT tag, CASE WHEN coalesce(pg_catalog.cardinality(acl),0)<=128 THEN pg_catalog.jsonb_build_array(tag,owner,{GRANTS}) END AS h FROM a) SELECT CASE WHEN count(*)=2 AND count(h)=2 THEN pg_catalog.encode(pg_catalog.sha256(pg_catalog.jsonb_send(pg_catalog.jsonb_agg(h ORDER BY tag COLLATE \"C\"))),'hex') END FROM parts");
    Ok(pg.rows(&sql, &[]).await?[0].get(0))
}

async fn image(pg: &Postgres) -> Result<Option<String>> {
    Ok(pg.rows(&image_query("digest"), &[]).await?[0].get(0))
}

/// Native GRANT/REVOKE resolves names in its own catalog lookup. Compare the
/// actual effective grants by OID with the baseline, not names parsed again.
pub(super) async fn verify_restored_principals(pg: &Postgres, marker: &Marker) -> Result<()> {
    let rows = pg
        .rows("SELECT lineage::text FROM ONLY _ntnt_replay.replay_v1", &[])
        .await?;
    if let [row] = rows.as_slice() {
        if let Some((roles, _)) = row.get::<_, Option<&str>>(0).and_then(split) {
            if principals(pg, false).await?.as_deref() == Some(roles) {
                return Ok(());
            }
        }
    }
    Err(unproven(
        marker,
        "the restored privileges do not match the original roles and grants.",
        &[],
    ))
}

pub(super) async fn baseline(pg: &Postgres) -> Result<Option<String>> {
    let Some(roles) = principals(pg, false).await? else {
        return Ok(None);
    };
    Ok(image(pg).await?.map(|seal| roles + &seal))
}

fn split(checkpoint: &str) -> Option<(&str, &str)> {
    (checkpoint.len() == 128
        && checkpoint
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| checkpoint.split_at(64))
}

fn transition<'a>(
    previous: Option<&str>,
    post: Option<&'a str>,
    pre: Option<&str>,
) -> Option<&'a str> {
    let previous = previous?;
    let post = post?;
    (post == previous || pre == Some(previous)).then_some(post)
}

async fn preimage(pg: &Postgres, snapshot: &str, pid: i32, a: i32, b: i32) -> Option<String> {
    // SET TRANSACTION SNAPSHOT does not accept a bind parameter. Accept
    // only PostgreSQL's ASCII identifier, never a quoted/catalog expression.
    if snapshot.is_empty()
        || snapshot.len() > 64
        || !snapshot.bytes().all(|x| x == b'-' || x.is_ascii_hexdigit())
    {
        return None;
    }
    let (secret, endpoint) = pg.replay.connection.as_ref()?;
    let peer = Postgres::connect(secret, endpoint).await.ok()?;
    peer.begin_readonly().await.ok()?;
    peer.batch(&format!("SET TRANSACTION SNAPSHOT '{snapshot}'"))
        .await
        .ok()?;
    let same_primary = "SELECT pg_catalog.current_setting('transaction_read_only')='on' AND NOT pg_catalog.pg_is_in_recovery()
        AND EXISTS (SELECT FROM pg_catalog.pg_locks WHERE locktype='advisory' AND classid=$1 AND objid=$2
        AND objsubid=2 AND pid=$3 AND pid<>pg_catalog.pg_backend_pid() AND granted
        AND database=(SELECT oid FROM pg_catalog.pg_database WHERE datname=pg_catalog.current_database()))";
    let row = peer
        .rows(same_primary, &[&(a as u32), &(b as u32), &pid])
        .await
        .ok()?;
    if !row[0].get::<_, bool>(0) {
        return None;
    }
    image(&peer).await.ok().flatten()
}

pub(super) async fn advance(pg: &Postgres, checkpoint: Option<&str>) -> Result<Option<String>> {
    let Some((roles, old)) = checkpoint.and_then(split) else {
        return Ok(None);
    };
    let can_export = "digest, pg_catalog.has_function_privilege('pg_catalog.pg_export_snapshot()', 'EXECUTE')
        AND pg_catalog.current_setting('transaction_isolation')='read committed'
        AND pg_catalog.has_function_privilege('pg_catalog.pg_try_advisory_xact_lock(integer,integer)', 'EXECUTE')";
    let row = pg.rows(&image_query(can_export), &[]).await?;
    let Some(post) = row[0].get::<_, Option<String>>(0) else {
        return Ok(None);
    };
    if post == old {
        return Ok(checkpoint.map(str::to_owned));
    }
    if !row[0].get::<_, bool>(1) || pg.replay.connection.is_none() {
        return Ok(None);
    }

    // READ COMMITTED: exporting a snapshot *after* reading the postimage
    // would compare different instants. Re-read in the export statement.
    // Export must be at transaction top level, not under record_xids' savepoint.
    let (a, b) = (rand::random::<i32>(), rand::random::<i32>());
    let export = "digest, pg_catalog.pg_export_snapshot(), pg_catalog.pg_backend_pid(), pg_catalog.pg_try_advisory_xact_lock($1,$2)";
    let rows = pg.rows(&image_query(export), &[&a, &b]).await?;
    let row = &rows[0];
    let post: Option<&str> = row.get(0);
    let pre = if post.is_some_and(|x| x != old) && row.get::<_, bool>(3) {
        preimage(pg, row.get(1), row.get(2), a, b).await
    } else {
        None
    };
    Ok(transition(Some(old), post, pre.as_deref()).map(|seal| roles.to_owned() + seal))
}

pub(super) async fn verify(pg: &Postgres, marker: &Marker) -> Result<()> {
    let refuse = || {
        unproven(marker, "the ACL/settings checkpoint is missing, changed, or no longer binds its original roles.", &[])
    };
    // The marker table is locked. Rewriting the row and later putting its
    // bytes back does not restore provenance. Compare only non-special XIDs
    // inside the checked horizon; do not infer authorship from a digest.
    let column = if marker.has_lineage {
        "lineage::text"
    } else {
        "NULL::text"
    };
    let proof = format!("SELECT {column} FROM ONLY _ntnt_replay.replay_v1 m WHERE EXISTS
        (SELECT FROM pg_catalog.unnest(m.xids) u(id) WHERE u.id::text::numeric % 4294967296 = m.xmin::text::numeric
        AND m.xmin::text::numeric >= 3 AND pg_catalog.pg_snapshot_xmax(pg_catalog.pg_current_snapshot())::text::numeric
        - u.id::text::numeric BETWEEN 1 AND 2147483647)");
    let rows = pg.rows(&proof, &[]).await?;
    let [r] = rows.as_slice() else {
        return Err(refuse());
    };
    if !marker.has_lineage {
        // Legacy markers cannot authorize an explicit object/column ACL or
        // restoration of any field. Keep plain no-restore recovery available.
        let sql = format!("SELECT EXISTS (SELECT FROM ({OBJECT_ACLS}) objects)");
        if pg.rows(&sql, &[]).await?[0].get::<_, bool>(0)
            || pg.public_state().await?.as_ref() != Some(&marker.public)
            || pg.database_state().await? != marker.database
        {
            return Err(refuse());
        }
        return Ok(());
    }
    let (roles, seal) = r
        .get::<_, Option<&str>>(0)
        .and_then(split)
        .ok_or_else(refuse)?;
    if image(pg).await?.as_deref() != Some(seal)
        || principals(pg, true).await.map_err(|_| refuse())?.as_deref() != Some(roles)
    {
        return Err(refuse());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_image_requires_its_committed_preimage() {
        let old = "v1:owner";
        let outside = "v2:owner,reader";
        let carried = "v3:owner,reader,PUBLIC";
        let own = "v3:owner,PUBLIC";
        assert_eq!(transition(Some(old), Some(carried), Some(outside)), None);
        assert_eq!(transition(Some(old), Some(own), Some(old)), Some(own));
        assert_eq!(transition(Some(old), Some(own), None), None);
        assert_eq!(transition(None, Some(own), None), None);
        assert_eq!(transition(Some(old), None, Some(old)), None);
        assert_eq!(transition(Some(old), Some(old), None), Some(old));
    }

    #[test]
    fn checkpoint_requires_two_complete_hex_digests() {
        let digest = "0e".repeat(32);
        assert_eq!(
            split(&digest.repeat(2)),
            Some((digest.as_str(), digest.as_str()))
        );
        for invalid in [
            String::new(),
            digest,
            "0".repeat(129),
            "00ZZ".repeat(32),
            "é".repeat(64),
        ] {
            assert!(split(&invalid).is_none());
        }
    }
}
