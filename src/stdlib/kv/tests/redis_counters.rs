//! Run against the disposable Redis 7 database in the backend contract job.
use super::*;

fn fixture() -> (OwnedKvHandle, RedisSocket) {
    use crate::stdlib::redis_test_server::HANG_GUARD;
    let url = std::env::var("NTNT_RETENTION_TEST_REDIS").unwrap();
    let ms = Value::Int(HANG_GUARD.as_millis().try_into().unwrap());
    let limits = Value::Map(HashMap::from([
        ("connect_timeout_ms".into(), ms.clone()),
        ("operation_timeout_ms".into(), ms),
    ]));
    let store = open_scoped_kv(&url, Some(&limits)).unwrap();
    let conn = RedisSocket::public(&url, public_timeouts(&url, Some(&limits)).unwrap()).unwrap();
    (store, conn)
}

// Compare absolute deadlines, not two samples of a ticking TTL.
fn deadline(conn: &mut RedisSocket, key: &str) -> i64 {
    redis::cmd("PEXPIRETIME").arg(key).query(conn).unwrap()
}

fn seed(conn: &mut RedisSocket, key: &str, bytes: &str) -> i64 {
    conn.set::<_, _, ()>(key, bytes).unwrap();
    assert!(conn.pexpire::<_, bool>(key, 1_000_000_000_123).unwrap());
    let at = deadline(conn, key);
    assert!(at > 0);
    at
}

#[test]
#[ignore = "requires a disposable Redis 7 database via NTNT_RETENTION_TEST_REDIS"]
fn rejects_text_without_changing_bytes_or_expiry() {
    let (store, mut conn) = fixture();
    let module = create_kv_module();
    let key = "kv:test:text";
    for raw in [
        // 0.6.12 stored this string verbatim. A new set() would escape it.
        r#"{"__ntnt_t":"int","v":1.7976931348623158e308,"v":3}"#,
        r#"{"v":5,"__ntnt_t":"string","__ntnt_t":"int"}"#,
        r#"{"__ntnt_t":"int","v":3.00000000000000001}"#,
        r#"{"__ntnt_t":"int","v":9223372036854775808}"#,
        r#"{"__ntnt_t":"int","v":-9223372036854775809}"#,
        r#"{"__ntnt_t":"int","v":-1.2e+0}"#,
        "42",
        "1e3",
        "0x10",
    ] {
        let at = seed(&mut conn, key, raw);
        assert!(matches!(kv_get(store.value(), key).unwrap(), Value::String(s) if s == raw));
        for op in ["incr", "decr", "incr_by", "decr_by"] {
            let mut args = vec![store.value().clone(), Value::String(key.into())];
            if op.ends_with("_by") {
                args.push(Value::Int(2));
            }
            let reply = get_fn(&module, op)(&args).unwrap();
            assert_eq!(conn.get::<_, String>(key).unwrap(), raw, "{op}");
            assert_eq!(deadline(&mut conn, key), at);
            assert!(matches!(unwrap_err(reply), Value::String(s) if s.contains("integer")));
        }
    }
}

#[test]
#[ignore = "requires a disposable Redis 7 database via NTNT_RETENTION_TEST_REDIS"]
fn reusing_a_legacy_counter_key_keeps_new_text_as_text() {
    let (store, mut conn) = fixture();
    let h = store.value();
    let key = "kv:test:reuse";
    let hint = format!("{key}:__type");
    conn.set::<_, _, ()>(&hint, "int").unwrap();
    seed(&mut conn, key, "12");
    assert_eq!(kv_incr(h, key, 1).unwrap(), 13);
    assert!(kv_expire(h, key, 0).unwrap());
    let text = Value::String("42".into());
    assert!(kv_set_nx(h, key, &text, None).unwrap());
    assert!(matches!(kv_get(h, key).unwrap(), Value::String(s) if s == "42"));
    assert!(matches!(
        unwrap_err(native_counter_delta(h, key, 1).unwrap()),
        Value::String(_)
    ));
    // Simulate an old hint still present before set's separate cleanup.
    kv_set(h, key, &Value::some(text), None).unwrap();
    conn.set::<_, _, ()>(&hint, "int").unwrap();
    assert!(matches!(
        unwrap_err(native_counter_delta(h, key, -1).unwrap()),
        Value::String(_)
    ));
    assert!(matches!(kv_get(h, key).unwrap(), Value::String(s) if s == "42"));
    kv_del(h, key).unwrap();
}

#[test]
#[ignore = "requires a disposable Redis 7 database via NTNT_RETENTION_TEST_REDIS"]
fn malformed_legacy_hint_does_not_turn_rejection_into_an_exception() {
    let (store, mut conn) = fixture();
    let key = "kv:test:malformed";
    let hint = format!("{key}:__type");
    conn.del::<_, ()>(&hint).unwrap();
    conn.lpush::<_, _, ()>(&hint, "int").unwrap();
    let at = seed(&mut conn, key, "42");
    assert!(matches!(
        unwrap_err(native_counter_delta(store.value(), key, 1).unwrap()),
        Value::String(_)
    ));
    assert_eq!(conn.get::<_, String>(key).unwrap(), "42");
    assert_eq!(deadline(&mut conn, key), at);
    kv_del(store.value(), key).unwrap();
}

#[test]
#[ignore = "requires a disposable Redis 7 database via NTNT_RETENTION_TEST_REDIS"]
fn returned_integers_match_storage_and_keep_the_deadline() {
    let (store, mut conn) = fixture();
    let h = store.value();
    let key = "kv:test:exact";
    let check = |amount, expected| {
        assert_eq!(kv_incr(h, key, amount).unwrap(), expected);
        assert!(matches!(kv_get(h, key).unwrap(), Value::Int(n) if n == expected));
    };
    kv_del(h, key).unwrap();
    check(100_000_000_000_000, 100_000_000_000_000);
    check(1, 100_000_000_000_001);
    check(1, 100_000_000_000_002);
    assert_eq!(deadline(&mut conn, key), -1);
    for (raw, start) in [
        (r#"{"v":1e+14,"__ntnt_t":"int"}"#, 100_000_000_000_000_i64),
        (r#"{"v":1.20e+1,"__ntnt_t":"int"}"#, 12),
        (r#"{"v":12e+1,"__ntnt_t":"int"}"#, 120),
        (r#"{"v":-120e-1,"__ntnt_t":"int"}"#, -12),
        (r#"{"__ntnt_t":"int","v":-1.2e+14}"#, -120_000_000_000_000),
    ] {
        let at = seed(&mut conn, key, raw);
        assert!(matches!(kv_get(h, key).unwrap(), Value::Int(n) if n == start));
        check(-1, start - 1);
        assert_eq!(deadline(&mut conn, key), at);
        assert_eq!(
            conn.get::<_, String>(key).unwrap(),
            serialize_value_envelope("KV", &Value::Int(start - 1)).unwrap()
        );
    }
    conn.set::<_, _, ()>(format!("{key}:__type"), "int")
        .unwrap();
    seed(&mut conn, key, "-5");
    check(7, 2);
    check(-1_000_000_003, -1_000_000_001);
    check(1_000_000_001, 0);
    kv_del(h, key).unwrap();
}

#[test]
#[ignore = "requires a disposable Redis 7 database via NTNT_RETENTION_TEST_REDIS"]
fn full_width_deltas_and_overflow_in_both_directions() {
    let (store, mut conn) = fixture();
    let h = store.value();
    let key = "kv:test:limits";
    for (start, delta, limit, step) in [(1, i64::MAX - 1, i64::MAX, 1), (0, i64::MIN, i64::MIN, -1)]
    {
        kv_set(h, key, &Value::Int(start), Some(1_000_000_000)).unwrap();
        let at = deadline(&mut conn, key);
        assert_eq!(kv_incr(h, key, delta).unwrap(), limit);
        assert!(matches!(kv_get(h, key).unwrap(), Value::Int(n) if n == limit));
        let before: String = conn.get(key).unwrap();
        let err = native_counter_delta(h, key, step).unwrap();
        assert!(matches!(unwrap_err(err), Value::String(s) if s.contains("range")));
        assert_eq!(conn.get::<_, String>(key).unwrap(), before);
        assert_eq!(deadline(&mut conn, key), at);
        assert_eq!(kv_incr(h, key, -step).unwrap(), limit - step);
    }
}
