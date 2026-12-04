//! Exception attributes in wire order. Dictionary-like details are emitted last.
use crate::doc::{JsonMap, Value};

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Attributes(JsonMap);

fn dictionary_details(value: &Value) -> bool {
    match value {
        Value::Object(_) => true,
        Value::Array(pairs) => pairs.iter().all(|pair| match pair {
            Value::Array(items) => matches!(items.as_slice(), [key, _] if !key.is_array() && !key.is_object()),
            Value::String(s) => s.chars().count() == 2,
            Value::Object(fields) => fields.len() == 2,
            _ => false,
        }),
        _ => false,
    }
}

impl Attributes {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        let last = self.0.get("details").filter(|v| dictionary_details(v));
        self.0.iter().filter(move |(k, _)| last.is_none() || k.as_str() != "details")
            .map(|(k, v)| (k.as_str(), v)).chain(last.map(|v| ("details", v)))
    }

    pub fn get(&self, name: &str) -> Option<&Value> { self.0.get(name) }

    pub fn set(&mut self, name: &str, value: Value) {
        if name == "details" && self.get(name).is_some_and(dictionary_details) {
            self.0.shift_remove(name);
        }
        self.0.insert(name.to_owned(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dictionary_details_keep_their_wire_order_across_replacements() {
        let mut attrs = Attributes::default();
        attrs.set("details", json!([["a", 1]]));
        attrs.set("cause", json!("x"));
        let keys = |a: &Attributes| a.iter().map(|(k, _)| k.to_owned()).collect::<Vec<_>>();
        assert_eq!(keys(&attrs), ["cause", "details"]);
        attrs.set("details", json!("unstructured"));
        attrs.set("status", json!(2));
        assert_eq!(keys(&attrs), ["cause", "details", "status"]);
        attrs.set("details", json!({}));
        assert_eq!(keys(&attrs), ["cause", "status", "details"]);
    }
}
