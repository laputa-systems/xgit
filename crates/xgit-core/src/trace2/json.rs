//! Compact JSON, as upstream `json-writer.c` writes it: strings are bytes, and only what JSON
//! forbids is escaped.

/// A finished JSON value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value(Vec<u8>);

impl Value {
    pub fn string(text: impl AsRef<[u8]>) -> Self {
        let mut out = vec![b'"'];
        for &byte in text.as_ref() {
            match byte {
                b'"' => out.extend_from_slice(b"\\\""),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x0c => out.extend_from_slice(b"\\f"),
                0x08 => out.extend_from_slice(b"\\b"),
                0..0x20 => out.extend_from_slice(format!("\\u{byte:04x}").as_bytes()),
                _ => out.push(byte),
            }
        }
        out.push(b'"');
        Self(out)
    }

    pub fn integer(number: impl Into<i64>) -> Self {
        Self(number.into().to_string().into_bytes())
    }

    pub fn unsigned(number: u64) -> Self {
        Self(number.to_string().into_bytes())
    }

    /// A number with a fixed count of decimals.
    pub fn decimal(number: f64, decimals: usize) -> Self {
        Self(format!("{number:.decimals$}").into_bytes())
    }

    pub fn boolean(value: bool) -> Self {
        Self(value.to_string().into_bytes())
    }

    pub fn null() -> Self {
        Self(b"null".to_vec())
    }

    pub fn array(items: impl IntoIterator<Item = Self>) -> Self {
        let mut out = vec![b'['];
        for (index, item) in items.into_iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&item.0);
        }
        out.push(b']');
        Self(out)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// An object under construction. Members keep their order.
#[derive(Clone, Debug, Default)]
pub struct Object(Vec<u8>);

impl Object {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn member(&mut self, key: &str, value: Value) {
        self.0.push(if self.0.is_empty() { b'{' } else { b',' });
        self.0.extend_from_slice(&Value::string(key).0);
        self.0.push(b':');
        self.0.extend_from_slice(&value.0);
    }

    pub fn finish(mut self) -> Value {
        if self.0.is_empty() {
            self.0.push(b'{');
        }
        self.0.push(b'}');
        Value(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_nest_and_strings_are_escaped() {
        let mut inner = Object::new();
        inner.member("s", Value::string(b"a\"\\\n\x01\x7f\xff"));
        inner.member("n", Value::array([Value::integer(-1), Value::decimal(0.5, 6), Value::null()]));
        let mut outer = Object::new();
        outer.member("in", inner.finish());
        outer.member("no", Object::new().finish());
        outer.member("t", Value::boolean(true));
        let expected = b"{\"in\":{\"s\":\"a\\\"\\\\\\n\\u0001\x7f\xff\",\"n\":[-1,0.500000,null]},\"no\":{},\"t\":true}";
        assert_eq!(outer.finish().as_bytes(), expected);
    }
}
