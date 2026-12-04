use super::*;

#[test]
fn packed_reads_and_clones_share_storage() {
    let array = Value::byte_array(vec![0, 255, 0]);
    let copy = array.clone();
    let bytes = array.as_packed_bytes().unwrap();
    assert_eq!(bytes, &[0, 255, 0]);
    assert_eq!(bytes.as_ptr(), copy.as_packed_bytes().unwrap().as_ptr());
    let Value::Array(items) = &copy else {
        panic!("not an array")
    };
    assert!(std::ptr::eq(&items[0], &items[2]));
    assert_eq!(array.type_name(), "Array");
    assert_eq!(array.to_string(), "[0, 255, 0]");
    assert!(!Value::byte_array(vec![]).is_truthy());
    assert!(Value::array(vec![]).as_packed_bytes().is_none());
}

#[test]
fn packed_snapshots_cross_threads_without_expansion() {
    use crate::stdlib::concurrent::SerializedValue;
    let original = Value::byte_array(vec![0, 128, 255]);
    let message = SerializedValue::from_value(&original).unwrap();
    let address = original.as_packed_bytes().unwrap().as_ptr() as usize;
    std::thread::spawn(move || {
        let received = message.to_value();
        let bytes = received
            .as_packed_bytes()
            .expect("transfer expanded an array");
        assert_eq!(bytes, &[0, 128, 255]);
        assert_eq!(bytes.as_ptr() as usize, address);
    })
    .join()
    .unwrap();
}

#[test]
fn packed_arrays_roundtrip_through_native_operations_and_mutation() {
    use crate::{lexer::Lexer, parser::Parser};
    let mut interp = Interpreter::new();
    interp.define_variable("original".into(), Value::byte_array(vec![0, 255]));
    let program = Parser::new(
        Lexer::new(
            r#"
import { base64_encode_bytes, base64_decode_bytes } from "std/crypto"
import { stringify } from "std/json"
let mut copy = original
copy[0] = 128
let mut mixed = copy
mixed[1] = "other"
let mut total = 0
for n in original { total = total + n }
let decoded = unwrap(base64_decode_bytes(base64_encode_bytes(original)))
let result_values = [original, copy, mixed, decoded, total, copy[-1], stringify(copy)]
result_values
"#,
        )
        .collect(),
    )
    .parse()
    .unwrap();
    let Value::Array(result) = interp.eval(&program).unwrap() else {
        panic!("expected array")
    };
    assert_eq!(result[0].as_packed_bytes(), Some(&[0, 255][..]));
    assert_eq!(result[1].as_packed_bytes(), Some(&[128, 255][..]));
    assert!(result[2].as_packed_bytes().is_none());
    assert!(Interpreter::values_equal(
        &result[2],
        &Value::array(vec![Value::Int(128), Value::String("other".into())])
    ));
    assert_eq!(result[3].as_packed_bytes(), result[0].as_packed_bytes());
    assert!(matches!(
        (&result[4], &result[5]),
        (Value::Int(255), Value::Int(255))
    ));
    assert!(matches!(&result[6], Value::String(s) if s == "[128,255]"));
}

#[test]
fn byte_consumers_borrow_and_dense_inputs_still_validate() {
    let packed = Value::byte_array(vec![0, 255]);
    let Value::Array(array) = &packed else {
        unreachable!()
    };
    let bytes = array.checked_bytes().unwrap();
    assert!(matches!(bytes, std::borrow::Cow::Borrowed(_)));
    assert_eq!(bytes.as_ptr(), packed.as_packed_bytes().unwrap().as_ptr());
    for invalid in [Value::Int(-1), Value::Int(256), Value::Bool(false)] {
        let dense = Array::from(vec![Value::Int(0), invalid]);
        assert!(dense.checked_bytes().is_none());
    }
}

#[test]
fn old_values_snapshot_packed_arrays_without_expansion() {
    let interp = Interpreter::new();
    let array = Value::byte_array(vec![1, 2, 3]);
    let snapshot = interp.value_to_stored(&array);
    assert_eq!(snapshot.to_string(), "[1, 2, 3]");
    let restored = interp.stored_to_value(&snapshot);
    assert_eq!(
        restored.as_packed_bytes().unwrap().as_ptr(),
        array.as_packed_bytes().unwrap().as_ptr()
    );
}

#[test]
fn packed_collection_edits_keep_integer_lists_compact() {
    use crate::{lexer::Lexer, parser::Parser};
    let mut interp = Interpreter::new();
    interp.define_variable("data".into(), Value::byte_array(vec![255, 0, 7]));
    let program = Parser::new(
        Lexer::new(
            r#"
import { sort, slice, reverse, concat, push } from "std/collections"
let added = concat([], data)
let sorted = sort(added)
let reversed = reverse(sorted)
let portion = slice(reversed, 1, 3)
let extended = push(portion, 8)
let mixed = push(extended, 256)
let result_values = [data, added, sorted, reversed, portion, extended, mixed]
result_values
"#,
        )
        .collect(),
    )
    .parse()
    .unwrap();
    let Value::Array(items) = interp.eval(&program).unwrap() else {
        panic!("not an array")
    };
    for (item, expected) in items.iter().zip([
        &[255, 0, 7][..],
        &[255, 0, 7],
        &[0, 7, 255],
        &[255, 7, 0],
        &[7, 0],
        &[7, 0, 8],
    ]) {
        assert_eq!(item.as_packed_bytes(), Some(expected));
    }
    assert!(items[6].as_packed_bytes().is_none());
    assert_eq!(items[6].to_string(), "[7, 0, 8, 256]");
}
