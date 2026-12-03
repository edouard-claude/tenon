use serde_json::Value;

// RFC 8785 orders unescaped property names by UTF-16 code units. Using serialized
// key bytes or Rust string ordering changes the digest for some Unicode objects.
pub(super) fn canonical(value: &Value) -> serde_json::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    write(value, &mut bytes)?;
    Ok(bytes)
}

fn write(value: &Value, bytes: &mut Vec<u8>) -> serde_json::Result<()> {
    match value {
        Value::Object(members) => {
            bytes.push(b'{');
            let mut members: Vec<_> = members.iter().collect();
            members.sort_unstable_by(|(left, _), (right, _)| {
                left.encode_utf16().cmp(right.encode_utf16())
            });
            for (i, (key, value)) in members.into_iter().enumerate() {
                if i > 0 {
                    bytes.push(b',');
                }
                serde_json::to_writer(&mut *bytes, key)?;
                bytes.push(b':');
                write(value, bytes)?;
            }
            bytes.push(b'}');
        }
        Value::Array(values) => {
            bytes.push(b'[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    bytes.push(b',');
                }
                write(value, bytes)?;
            }
            bytes.push(b']');
        }
        Value::Number(number) => {
            // parse() has checked the safe integer bound and JSON cannot represent NaN.
            let value = number.as_f64().expect("validated finite JSON number");
            bytes.extend_from_slice(ryu_js::Buffer::new().format_finite(value).as_bytes());
        }
        scalar => serde_json::to_writer(bytes, scalar)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::canonical;
    use tenon_protocol::json::parse_strict as parse;

    #[test]
    fn utf16_order_uses_unescaped_names_and_ecmascript_numbers() {
        let input = r#"{"\ue000":1e-6,"😀":1e-7,"\n":-0.0,"!":3.330000}"#;
        let expected = r#"{"\n":0,"!":3.33,"😀":1e-7,"":0.000001}"#;
        assert_eq!(
            canonical(&parse(input.as_bytes()).unwrap()).unwrap(),
            expected.as_bytes()
        );
    }
}
