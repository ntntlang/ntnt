use ntnt::{error::IntentError, interpreter::Value, stdlib::time};

fn call(name: &str, args: &[Value]) -> Result<Value, IntentError> {
    let Value::NativeFunction { func, .. } = &time::init()[name] else {
        panic!("missing native std/time function: {name}");
    };
    func(args)
}

fn format_in(ts: i64, tz: &str, pattern: &str) -> String {
    let value = call(
        "format_in",
        &[
            Value::Int(ts),
            Value::String(tz.into()),
            Value::String(pattern.into()),
        ],
    )
    .unwrap();
    let Value::String(value) = value else {
        panic!("expected String, got {value:?}")
    };
    value
}

#[test]
fn timezone_displays_the_actual_instants_on_both_sides_of_dst_transitions() {
    let pattern = "%F %T %Z %:z";
    for (ts, expected) in [
        // Spring gap: no local 02:00 occurs.
        (1741503599, "2025-03-09 01:59:59 EST -05:00"),
        (1741503600, "2025-03-09 03:00:00 EDT -04:00"),
        // Autumn fold: both UTC timestamps display the same local 01:30.
        (1762061400, "2025-11-02 01:30:00 EDT -04:00"),
        (1762065000, "2025-11-02 01:30:00 EST -05:00"),
    ] {
        assert_eq!(format_in(ts, "America/New_York", pattern), expected);
    }
}

#[test]
fn timezone_keeps_designations_distinct_from_numeric_offsets() {
    let pattern = "%F %T [%Z] %::z %s %%Z";
    assert_eq!(
        format_in(-2208988800, "Europe/Paris", pattern),
        "1900-01-01 00:09:21 [PMT] +00:09:21 -2208988800 %Z"
    );
    assert_eq!(
        format_in(0, "Asia/Kathmandu", pattern),
        "1970-01-01 05:30:00 [+0530] +05:30:00 0 %Z"
    );
    assert_eq!(
        format_in(253402300800, "UTC", pattern),
        "+10000-01-01 00:00:00 [UTC] +00:00:00 253402300800 %Z"
    );
    let ts = 1762061400;
    let args = [Value::Int(ts), Value::String("US/Eastern".into())];
    let value = call("to_timezone", &args).unwrap();
    let Value::Map(row) = value else {
        panic!("expected Map, got {value:?}")
    };
    assert!(matches!(row["timestamp"], Value::Int(t) if t == ts));
    assert!(matches!(row["hour"], Value::Int(1)));
    assert!(matches!(row["minute"], Value::Int(30)));
    assert!(matches!(&row["offset"], Value::String(s) if s == "EDT"));
    assert!(matches!(&row["timezone"], Value::String(s) if s == "US/Eastern"));
}

#[test]
fn timezone_accepts_the_curated_list_but_rejects_misspellings_and_fixed_offsets() {
    let value = call("list_timezones", &[]).unwrap();
    let Value::Array(zones) = value else {
        panic!("expected Array, got {value:?}")
    };
    assert_eq!(zones.len(), 26);
    for zone in zones.iter() {
        let Value::String(zone) = zone else {
            panic!("expected String, got {zone:?}")
        };
        assert!(!format_in(0, zone, "%Z").is_empty(), "{zone}");
    }
    for invalid in [
        "",
        "america/new_york",
        "America/New_York ",
        "+05:30",
        "../UTC",
    ] {
        let err = call(
            "to_timezone",
            &[Value::Int(0), Value::String(invalid.into())],
        )
        .unwrap_err();
        assert!(err.to_string().contains("Invalid timezone"), "{err}");
    }
}

#[test]
fn bundled_timezone_rules_include_vancouvers_last_clock_change() {
    // After the March 2026 switch, Vancouver no longer returns to UTC−08 in winter.
    assert_eq!(
        format_in(1794744000, "America/Vancouver", "%F %T %:z"),
        "2026-11-15 05:00:00 -07:00"
    );
}
