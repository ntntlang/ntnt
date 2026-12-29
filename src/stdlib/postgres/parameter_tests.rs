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

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn nulls_and_numbers_survive_a_parameter_round_trip() {
    let db = connect_test_db();
    for (ty, first) in [
        ("int2", Value::Int(7)),
        ("int4", Value::Int(7)),
        ("int8", Value::Int(7)),
        ("text", Value::String("seven".into())),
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

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn numeric_is_not_limited_to_the_drivers_decimal_range() {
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
}

#[test]
#[ignore = "requires NTNT_POSTGRES_TEST_URL"]
fn an_invalid_parameter_cannot_write_a_row() {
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
            matches!(result, Value::EnumValue { ref variant, .. } if variant == "Err"),
            "{result}"
        );
    }
    ok(pg_execute(&db.0, sql, &[Value::some(Value::Int(5))]));
    let rows = ok(pg_query(&db.0, "SELECT id FROM amounts", &[]));
    assert_eq!(rows.to_string(), "[{ id: 5 }]");
}
