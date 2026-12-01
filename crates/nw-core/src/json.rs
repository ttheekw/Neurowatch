//! Panic-free access to loosely typed JSON.
//!
//! `value["key"]` on a `serde_json::Value` reads as `Null` when the key is
//! missing, but writing through the index panics on anything that is not an
//! object, and clippy's `indexing_slicing` rejects both. These helpers keep
//! the same reading behaviour without an index operator.

use serde_json::Value;

static NULL: Value = Value::Null;

/// Reads and writes of one object member that never panic.
pub trait ValueExt {
    /// The member `key`, or `Null` when this is not an object or has no such
    /// member (what `value[key]` returns).
    fn at(&self, key: &str) -> &Value;

    /// The element `index`, or `Null` when this is not an array or is shorter.
    fn nth(&self, index: usize) -> &Value;

    /// Set the member `key`. `Null` becomes an object first (as with
    /// `value[key] = ...`); any other non-object is left unchanged and
    /// `false` is returned.
    fn set(&mut self, key: &str, member: Value) -> bool;
}

impl ValueExt for Value {
    fn at(&self, key: &str) -> &Value {
        self.get(key).unwrap_or(&NULL)
    }

    fn nth(&self, index: usize) -> &Value {
        self.get(index).unwrap_or(&NULL)
    }

    fn set(&mut self, key: &str, member: Value) -> bool {
        if self.is_null() {
            *self = Value::Object(serde_json::Map::new());
        }
        match self.as_object_mut() {
            Some(object) => {
                object.insert(key.to_owned(), member);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ValueExt;
    use serde_json::{json, Value};

    #[test]
    fn at_reads_like_the_index_operator() {
        let value = json!({"a": {"b": 3}, "list": [1, 2]});
        assert_eq!(value.at("a").at("b"), &json!(3));
        assert_eq!(value.at("missing").at("deeper"), &Value::Null);
        assert_eq!(json!("text").at("a"), &Value::Null);
        assert_eq!(value.at("list").nth(1), &json!(2));
        assert_eq!(value.at("list").nth(9), &Value::Null);
    }

    #[test]
    fn set_never_panics() {
        let mut value = Value::Null;
        assert!(value.set("a", json!(1)));
        assert_eq!(value, json!({"a": 1}));
        let mut array = json!([1]);
        assert!(!array.set("a", json!(1)));
        assert_eq!(array, json!([1]));
    }
}
