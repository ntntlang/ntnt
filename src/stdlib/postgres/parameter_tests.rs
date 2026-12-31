use super::*;
use tokio_postgres::types::{FromSql, Type};

fn encode(value: Value, ty: Type) -> std::result::Result<bytes::BytesMut, String> {
    let param = value_to_sql_param(&value).map_err(|e| e.to_string())?;
    let mut bytes = bytes::BytesMut::new();
    param
        .to_sql_checked(&ty, &mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

#[test]
fn json_parameters_keep_the_original_number_tokens() {
    let input = r#"{"big":123456789012345678901,"n":1.0000000000000007}"#;
    for ty in [Type::JSON, Type::JSONB] {
        let raw = encode(Value::String(input.into()), ty.clone()).unwrap();
        let json = if ty == Type::JSONB {
            assert_eq!(raw[0], 1);
            &raw[1..]
        } else {
            &raw[..]
        };
        assert_eq!(json, input.as_bytes());
        assert!(encode(Value::String("{bad}".into()), ty).is_err());
    }
}

#[test]
fn decimal_text_is_rounded_once_to_the_destination_precision() {
    for input in ["1.0000000596046448", "7.006492321624086e-46", "-0e99"] {
        let actual = encode(Value::String(input.into()), Type::FLOAT4).unwrap();
        assert_eq!(actual.as_ref(), input.parse::<f32>().unwrap().to_be_bytes());
    }
}

#[test]
fn narrowing_errors_name_the_original_type() {
    assert_eq!(
        encode(Value::Float(40000.0), Type::INT2).unwrap_err(),
        "cannot bind Float to int2"
    );
    assert_eq!(
        encode(Value::String("2e-46".into()), Type::FLOAT4).unwrap_err(),
        "cannot bind String to float4"
    );
}

#[test]
fn bind_uses_the_requested_type_not_the_size_of_the_input() {
    for input in [Value::Int(5), Value::some(Value::ok(Value::Int(5)))] {
        let encoded = encode(input, Type::FLOAT4).unwrap();
        assert_eq!(f32::from_sql(&Type::FLOAT4, &encoded).unwrap(), 5.0);
    }
    assert_eq!(
        encode(Value::Bool(true), Type::TEXT).unwrap().as_ref(),
        b"true"
    );
    for (input, ty) in [
        (Value::Float(2.5), Type::INT8),
        (Value::Float(f64::NAN), Type::INT8),
        (Value::Float(1e300), Type::NUMERIC),
        (Value::Float(1e300), Type::FLOAT4),
        (Value::Int(40_000), Type::INT2),
        (Value::Int(1 << 40), Type::INT4),
        (Value::String("do not echo".into()), Type::NUMERIC),
        (Value::Bool(true), Type::INT4),
        (Value::Float(5.0), Type::TIMESTAMPTZ),
        (Value::Float(1e-50), Type::FLOAT4),
        (Value::String("1e500".into()), Type::FLOAT8),
        (Value::String("1e-500".into()), Type::FLOAT8),
        (Value::Int(5_000_000_000), Type::TIMESTAMP),
        (Value::Int(1), Type::BOOL),
        (
            Value::ok(Value::err(Value::String("do not echo".into()))),
            Type::TEXT,
        ),
        (Value::array(vec![Value::Int(1)]), Type::INT4),
    ] {
        let error = encode(input, ty.clone()).expect_err(ty.name());
        assert!(!error.contains("do not echo"));
    }
}

#[test]
fn whole_floats_and_json_scalars_keep_their_meaning() {
    for value in [
        Value::Float(5.0),
        Value::Int(5),
        Value::some(Value::Int(5)),
        Value::ok(Value::String("5".into())),
    ] {
        for ty in [
            Type::INT2,
            Type::INT4,
            Type::INT8,
            Type::FLOAT4,
            Type::FLOAT8,
            Type::NUMERIC,
            Type::JSONB,
            Type::TEXT,
        ] {
            let bytes = encode(value.clone(), ty.clone()).unwrap();
            let text = match ty {
                Type::INT2 => i16::from_sql(&ty, &bytes).unwrap().to_string(),
                Type::INT4 => i32::from_sql(&ty, &bytes).unwrap().to_string(),
                Type::INT8 => i64::from_sql(&ty, &bytes).unwrap().to_string(),
                Type::FLOAT4 => f32::from_sql(&ty, &bytes).unwrap().to_string(),
                Type::FLOAT8 => f64::from_sql(&ty, &bytes).unwrap().to_string(),
                Type::NUMERIC => rust_decimal::Decimal::from_sql(&ty, &bytes)
                    .unwrap()
                    .to_string(),
                Type::JSONB => serde_json::Value::from_sql(&ty, &bytes)
                    .unwrap()
                    .to_string(),
                _ => String::from_sql(&ty, &bytes).unwrap(),
            };
            assert_eq!(text, "5", "{ty}");
        }
    }
    assert!(encode(Value::Float(9_223_372_036_854_775_808.0), Type::INT8).is_err());
    let tiny = encode(Value::Float(1e-28), Type::NUMERIC).unwrap();
    assert_eq!(
        rust_decimal::Decimal::from_sql(&Type::NUMERIC, &tiny).unwrap(),
        rust_decimal::Decimal::new(1, 28)
    );
    assert!(encode(Value::Float(1e-29), Type::NUMERIC).is_err());
    let domain = Type::new(
        "amount".into(),
        19_432,
        tokio_postgres::types::Kind::Domain(Type::INT8),
        "public".into(),
    );
    assert_eq!(
        encode(Value::some(Value::Int(7)), domain).unwrap().as_ref(),
        &7_i64.to_be_bytes()
    );
    assert_eq!(
        encode(Value::Bool(false), Type::JSON).unwrap().as_ref(),
        b"false"
    );
}

#[test]
fn each_list_item_uses_the_scalar_encoder() {
    let input = Value::array(vec![
        Value::none(),
        Value::some(Value::Int(4)),
        Value::ok(Value::Float(2.5)),
    ]);
    let empty = encode(Value::array(vec![]), Type::INT4_ARRAY).unwrap();
    assert!(Vec::<i32>::from_sql(&Type::INT4_ARRAY, &empty)
        .unwrap()
        .is_empty());
    let bytes = encode(input, Type::FLOAT8_ARRAY).unwrap();
    assert_eq!(
        Vec::<Option<f64>>::from_sql(&Type::FLOAT8_ARRAY, &bytes).unwrap(),
        [None, Some(4.0), Some(2.5)]
    );
}

fn ok(value: Result<Value>) -> Value {
    match value.unwrap() {
        Value::EnumValue {
            enum_name,
            variant,
            mut values,
        } if enum_name == "Result" && variant == "Ok" => values.remove(0),
        _ => panic!("expected a successful database operation"),
    }
}
struct Connection(Value);
impl Drop for Connection {
    fn drop(&mut self) {
        if has_active_txn(&self.0) {
            let _ = pg_rollback(&self.0);
        }
        let _ = pg_close(&self.0);
    }
}

fn connect_test_db() -> Connection {
    let url = std::env::var("NTNT_POSTGRES_TEST_URL").expect("disposable test database");
    Connection(ok(pg_connect(&url)))
}

// Bound the entire test, including teardown: connect_timeout ends at login.
fn in_parent() -> bool {
    use crate::bounded_output::BoundedOutput;
    const CHILD: &str = "NTNT_TEST_SQL_PARAMETERS";
    let thread = std::thread::current();
    let name = thread.name().expect("named test");
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--nocapture"])
        .env(CHILD, name)
        .bounded_output();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    true
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn enum_validation_is_local_and_tracks_label_changes() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    ok(pg_begin(&db.0));
    ok(pg_execute(
        &db.0,
        "CREATE TYPE pg_temp.tint AS ENUM ('red', 'blue')",
        &[],
    ));
    let ask = |name: &str| {
        pg_query(
            &db.0,
            "SELECT $1::pg_temp.tint::text AS v",
            &[Value::String(name.into())],
        )
    };
    assert_eq!(ok(ask("red")).to_string(), "[{ v: red }]");
    let err = ask("private-label").unwrap();
    assert!(
        matches!(&err, Value::EnumValue { enum_name, variant, .. } if enum_name == "Result" && variant == "Err")
    );
    assert!(!err.to_string().contains("private-label"));
    ok(pg_execute(
        &db.0,
        "ALTER TYPE pg_temp.tint RENAME VALUE 'red' TO 'orange'",
        &[],
    ));
    assert_eq!(ok(ask("orange")).to_string(), "[{ v: orange }]");
    assert!(ask("red")
        .unwrap()
        .to_string()
        .contains("cannot bind String"));
    assert_eq!(ok(ask("blue")).to_string(), "[{ v: blue }]");
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn postgres_accepts_compatible_text_and_verifies_json_numbers() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    let sql = "SELECT encode($1::bytea,'hex') = '616263' AND $2::xml::text = '<a/>' AND $3::name = '5' AND $4::name = '2.5' AND $5::name = 'false' AND $6::json::text = '123456789012345678901' AND $7::jsonb = '1.0000000000000007'::jsonb AS ok";
    let rows = ok(pg_query(
        &db.0,
        sql,
        &[
            Value::String("abc".into()),
            Value::String("<a/>".into()),
            Value::Int(5),
            Value::Float(2.5),
            Value::Bool(false),
            Value::String("123456789012345678901".into()),
            Value::String("1.0000000000000007".into()),
        ],
    ));
    assert_eq!(rows.to_string(), "[{ ok: true }]");
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn nulls_and_numbers_survive_a_parameter_round_trip() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    for (ty, first) in [
        ("int2", Value::Int(7)),
        ("int4", Value::Int(7)),
        ("int8", Value::Int(7)),
        ("text", Value::String("seven".into())),
        ("name", Value::String("seven".into())),
        ("varchar", Value::String("seven".into())),
        ("real", Value::Float(2.5)),
        ("double precision", Value::Float(2.5)),
        ("numeric", Value::Float(2.5)),
        ("bool", Value::Bool(false)),
        (
            "uuid",
            Value::String("00000000-0000-0000-0000-000000000001".into()),
        ),
    ] {
        let values = Value::array(vec![Value::none(), Value::some(first.clone())]);
        let sql = format!("SELECT $1::{ty}[] AS v");
        let rows = ok(pg_query(&db.0, &sql, &[Value::ok(values)]));
        let Value::Array(list) = rows else {
            panic!("expected rows")
        };
        let Value::Map(row) = &list[0] else {
            panic!("expected a row")
        };
        let Value::Array(items) = &row["v"] else {
            panic!("lost {ty}[]")
        };
        assert_eq!(items.len(), 2);
        assert!(
            matches!(&items[0], Value::EnumValue { enum_name, variant, values } if enum_name == "Option" && variant == "None" && values.is_empty())
        );
        assert_eq!(items[1].type_name(), first.type_name(), "{ty}");
        assert_eq!(items[1].to_string(), first.to_string(), "{ty}");
    }
}

fn assert_read_error(result: Result<Value>, column: &str, ty: &str) -> String {
    let Value::EnumValue {
        enum_name,
        variant,
        values,
    } = result.unwrap()
    else {
        panic!("expected a query Result");
    };
    assert_eq!(enum_name, "Result");
    assert_eq!(variant, "Err", "unreadable {column} ({ty})");
    let [Value::String(message)] = values.as_slice() else {
        panic!("expected a string error");
    };
    assert!(
        message.contains(&format!("{column:?}")) && message.contains(ty),
        "{message}"
    );
    assert!(!message.contains("private-709") && !message.contains("SELECT"));
    message.clone()
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn a_composite_is_not_a_text_extension_even_if_the_name_matches() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    ok(pg_begin(&db.0));
    ok(pg_execute(
        &db.0,
        "CREATE TYPE pg_temp.citext AS (v int)",
        &[],
    ));
    // The binary record for 42 happens to be valid UTF-8, including its framing.
    assert_read_error(
        pg_query_one(&db.0, "SELECT ROW(42)::pg_temp.citext AS item", &[]),
        "item",
        "citext",
    );
    // ALTER TYPE preserves the OID, but a connection may cache the old name.
    ok(pg_execute(
        &db.0,
        "ALTER TYPE pg_temp.citext RENAME TO renamed",
        &[],
    ));
    let Value::Array(rows) = ok(pg_query(
        &db.0,
        "SELECT 'pg_temp.renamed'::regtype::oid::text AS id",
        &[],
    )) else {
        panic!("expected rows")
    };
    let Value::Map(row) = &rows[0] else {
        panic!("expected a row")
    };
    let message = assert_read_error(
        pg_query(&db.0, "SELECT ROW(42)::pg_temp.renamed AS item", &[]),
        "item",
        "driver type",
    );
    assert!(message.contains(&format!("OID {}", row["id"])), "{message}");
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn unreadable_columns_fail_the_query_not_just_one_field() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    let mixed = "SELECT cells FROM (VALUES (1, ARRAY[1, NULL, 3]),
                 (2, ARRAY[[4, 5], [6, 7]])) t(n, cells) ORDER BY n";
    // The pool uses the statement cache; an explicit transaction bypasses it.
    for transaction in [false, true] {
        if transaction {
            ok(pg_begin(&db.0));
        }
        assert_read_error(pg_query(&db.0, mixed, &[]), "cells", "int4[]");
        for (sql, column, ty) in [
            ("SELECT ARRAY[[1, 2], [3, 4]] AS matrix", "matrix", "int4[]"),
            ("SELECT 'private-709'::bytea AS payload", "payload", "bytea"),
            ("SELECT 'infinity'::date AS deadline", "deadline", "date"),
            ("SELECT '1 2'::int2vector AS keys", "keys", "int2vector"),
            ("SELECT '1 2'::oidvector AS keys", "keys", "oidvector"),
        ] {
            assert_read_error(pg_query_one(&db.0, sql, &[]), column, ty);
        }
        // A decode error must not replay a write or abort its transaction.
        if transaction {
            ok(pg_execute(&db.0, "CREATE TEMP TABLE seen (n int)", &[]));
            assert_read_error(
                pg_query_one(
                    &db.0,
                    "INSERT INTO seen VALUES (1) RETURNING point(n,n) AS coords",
                    &[],
                ),
                "coords",
                "point",
            );
            assert_eq!(
                ok(pg_query(&db.0, "SELECT n FROM seen", &[])).to_string(),
                "[{ n: 1 }]"
            );
            ok(pg_rollback(&db.0));
        }
        assert_eq!(
            ok(pg_query(&db.0, "SELECT 1 AS n", &[])).to_string(),
            "[{ n: 1 }]"
        );
    }
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn sql_null_is_not_an_unsupported_value_or_a_void_result() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    let sql = "SELECT NULL::point AS missing, NULL::integer[] AS absent_list,
               ARRAY[1,NULL,3] AS items, NULL::void AS missing_void, ''::void AS nothing_returned";
    let Value::Array(rows) = ok(pg_query(&db.0, sql, &[])) else {
        panic!("expected rows")
    };
    let Value::Map(row) = &rows[0] else {
        panic!("expected a row")
    };
    for key in ["missing", "absent_list", "missing_void"] {
        assert!(
            matches!(&row[key], Value::EnumValue { enum_name, variant, values }
            if enum_name == "Option" && variant == "None" && values.is_empty()),
            "{key}"
        );
    }
    assert!(matches!(row["nothing_returned"], Value::Unit));
    assert_eq!(row["items"].to_string(), "[1, none, 3]");
    let empty = ok(pg_query_one(
        &db.0,
        "SELECT point(7, 8) AS p WHERE false",
        &[],
    ));
    assert!(matches!(empty, Value::EnumValue { enum_name, variant, .. }
        if enum_name == "Option" && variant == "None"));
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn numeric_is_not_limited_to_the_drivers_decimal_range() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    for (sql, expected) in [
        ("0", 0.0),
        ("123400005678.00009", 123400005678.00009),
        ("1e32", 1e32),
        ("-1e50", -1e50),
        ("1e-70", 1e-70),
        ("-0.0000000025", -2.5e-9),
    ] {
        let rows = ok(pg_query(&db.0, &format!("SELECT {sql}::numeric AS v"), &[]));
        let Value::Array(list) = rows else {
            panic!("expected rows")
        };
        let Value::Map(row) = &list[0] else {
            panic!("expected a row")
        };
        assert!(
            matches!(row["v"], Value::Float(v) if v == expected),
            "{row:?}"
        );
    }
    let rows = ok(pg_query(&db.0,
        "SELECT ARRAY[1e400, -1e-400, 'NaN'::numeric, 'Infinity'::numeric, '-Infinity'::numeric] AS v",
        &[],
    ));
    let Value::Array(rows) = rows else {
        panic!("expected rows")
    };
    let Value::Map(row) = &rows[0] else {
        panic!("expected a row")
    };
    let Value::Array(values) = &row["v"] else {
        panic!("lost numeric array")
    };
    let expected = ["1e400", "-1e-400", "NaN", "Infinity", "-Infinity"];
    assert_eq!(values.len(), expected.len());
    for (value, text) in values.iter().zip(expected) {
        assert!(matches!(value, Value::String(s) if s == text), "{value:?}");
    }
    for scale in 16381..=16383 {
        let sql = format!("SELECT 1e-{scale}::numeric AS n");
        let rows = ok(pg_query(&db.0, &sql, &[]));
        let Value::Array(rows) = rows else {
            panic!("expected rows")
        };
        let Value::Map(row) = &rows[0] else {
            panic!("expected a row")
        };
        let compare = format!("SELECT $1::text::numeric = 1e-{scale}::numeric AS ok");
        assert_eq!(
            ok(pg_query(&db.0, &compare, &[row["n"].clone()])).to_string(),
            "[{ ok: true }]"
        );
    }
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn an_invalid_parameter_cannot_write_a_row() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    ok(pg_begin(&db.0));
    ok(pg_execute(
        &db.0,
        "CREATE TEMP TABLE amounts (id bigint) ON COMMIT DROP",
        &[],
    ));
    let sql = "INSERT INTO amounts VALUES ($1)";
    for bad in [Value::Float(2.5), Value::some(Value::err(Value::Int(9)))] {
        let result = pg_execute(&db.0, sql, &[bad]).unwrap();
        assert!(
            matches!(&result, Value::EnumValue { enum_name, variant, .. } if enum_name == "Result" && variant == "Err"),
            "{result}"
        );
    }
    ok(pg_execute(&db.0, sql, &[Value::some(Value::Int(5))]));
    let rows = ok(pg_query(&db.0, "SELECT id FROM amounts", &[]));
    assert_eq!(rows.to_string(), "[{ id: 5 }]");
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn bad_json_parameters_leave_the_transaction_usable() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    ok(pg_begin(&db.0));
    let sql = "SELECT $1::jsonb AS doc";
    for input in [
        r#"{"v":"\uD800"}"#,
        r#"{"v":"\uDC00"}"#,
        r#"{"ok":true,"n":1e400}"#,
    ] {
        let result = pg_query(&db.0, sql, &[Value::String(input.into())]).unwrap();
        assert!(
            matches!(&result, Value::EnumValue { enum_name, variant, .. } if enum_name == "Result" && variant == "Err")
        );
        assert!(result.to_string().contains("cannot bind String"));
        assert_eq!(
            ok(pg_query(&db.0, "SELECT 1 AS n", &[])).to_string(),
            "[{ n: 1 }]"
        );
    }
    ok(pg_query(
        &db.0,
        sql,
        &[Value::String(r#"{"v":"\uD83D\uDE00"}"#.into())],
    ));
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn existing_out_of_range_json_is_preserved_as_text_not_sql_null() {
    if in_parent() {
        return;
    }
    let db = connect_test_db();
    let sql =
        r#"SELECT v, v::text AS expected FROM (VALUES ('{"ok":true,"n":1e400}'::jsonb)) t(v)"#;
    let Value::Array(rows) = ok(pg_query(&db.0, sql, &[])) else {
        panic!("expected rows")
    };
    let Value::Map(row) = &rows[0] else {
        panic!("expected row")
    };
    assert!(
        matches!((&row["v"], &row["expected"]), (Value::String(v),Value::String(expected)) if v==expected)
    );
}
