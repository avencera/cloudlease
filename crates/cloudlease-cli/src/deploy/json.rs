//! JSON values as JavaScript sees them once `JSON.parse` has read them, so the deploy check
//! compares what Node compared: numbers are doubles, and an object keeps its first key order
//! with the last value of a repeated key

use std::fmt::{self, Formatter};

use jsonc_parser::ast::{ObjectPropName, Value as JsoncValue};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

/// A parsed JSON value
#[derive(Debug, Clone, PartialEq)]
pub enum JsValue {
    /// `null`
    Null,
    /// `true` or `false`
    Bool(bool),
    /// Any number, as the double JavaScript holds it
    Number(f64),
    /// A string
    String(String),
    /// An array
    Array(Vec<JsValue>),
    /// An object
    Object(JsObject),
}

/// A JSON object's entries in JavaScript's order: first appearance of each key, last value
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsObject(Vec<(String, JsValue)>);

impl JsObject {
    /// Sets `key` as a JavaScript assignment does: a new key goes last, a repeated key keeps
    /// its place and takes the new value
    pub fn insert(&mut self, key: String, value: JsValue) {
        match self.0.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, slot)) => *slot = value,
            None => self.0.push((key, value)),
        }
    }

    /// The value of `key`
    pub fn get(&self, key: &str) -> Option<&JsValue> {
        self.0
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value)
    }

    /// Takes the value of `key` out of the object
    pub fn take(&mut self, key: &str) -> Option<JsValue> {
        let index = self.0.iter().position(|(existing, _)| existing == key)?;
        Some(self.0.remove(index).1)
    }

    /// The entries, in order
    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsValue)> {
        self.0.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// How many keys the object has
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the object has no keys
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl JsValue {
    /// Whether two values serialize the same once object keys are sorted, the comparison
    /// deploy.sh made with its `canonical` function
    ///
    /// Numbers compare by value, so `3` and `3.0` match; a string never matches a number
    pub fn same_json(&self, other: &JsValue) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same_json(b))
            }
            // keys are unique on both sides, so equal length and every key matching is set
            // equality
            (Self::Object(a), Self::Object(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .all(|(key, value)| b.get(key).is_some_and(|other| value.same_json(other)))
            }
            _ => false,
        }
    }

    /// The object, if this is one
    pub fn as_object(&self) -> Option<&JsObject> {
        match self {
            Self::Object(object) => Some(object),
            _ => None,
        }
    }

    /// Converts a JSONC syntax tree, refusing a number literal that is not a decimal number
    pub fn from_jsonc(value: JsoncValue<'_>) -> Result<Self, String> {
        Ok(match value {
            JsoncValue::NullKeyword(_) => Self::Null,
            JsoncValue::BooleanLit(lit) => Self::Bool(lit.value),
            // JSON.parse rounds the text to the nearest double, as f64 parsing does
            JsoncValue::NumberLit(lit) => Self::Number(
                lit.value
                    .parse()
                    .map_err(|_| format!("{} is not a JSON number", lit.value))?,
            ),
            JsoncValue::StringLit(lit) => Self::String(lit.value.into_owned()),
            JsoncValue::Array(array) => Self::Array(
                array
                    .elements
                    .into_iter()
                    .map(Self::from_jsonc)
                    .collect::<Result<_, _>>()?,
            ),
            JsoncValue::Object(object) => {
                let mut entries = JsObject::default();
                for prop in object.properties {
                    let key = match prop.name {
                        ObjectPropName::String(lit) => lit.value.into_owned(),
                        ObjectPropName::Word(word) => word.value.to_owned(),
                    };
                    entries.insert(key, Self::from_jsonc(prop.value)?);
                }
                Self::Object(entries)
            }
        })
    }
}

/// Shows a value as a JavaScript template literal would, with `undefined` for a missing one
pub fn js_display(value: Option<&JsValue>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(JsValue::Null) => "null".to_owned(),
        Some(JsValue::Bool(b)) => b.to_string(),
        Some(JsValue::Number(n)) => n.to_string(),
        Some(JsValue::String(s)) => s.clone(),
        Some(JsValue::Array(items)) => items
            .iter()
            .map(|item| match item {
                JsValue::Null => String::new(),
                other => js_display(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(JsValue::Object(_)) => "[object Object]".to_owned(),
    }
}

impl<'de> Deserialize<'de> for JsValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(JsValueVisitor)
    }
}

struct JsValueVisitor;

impl<'de> Visitor<'de> for JsValueVisitor {
    type Value = JsValue;

    fn expecting(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<JsValue, E> {
        Ok(JsValue::Null)
    }

    fn visit_none<E>(self) -> Result<JsValue, E> {
        Ok(JsValue::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<JsValue, D::Error> {
        JsValue::deserialize(deserializer)
    }

    fn visit_bool<E>(self, value: bool) -> Result<JsValue, E> {
        Ok(JsValue::Bool(value))
    }

    // JavaScript holds every number as a double, so large integers round the same way
    fn visit_i64<E>(self, value: i64) -> Result<JsValue, E> {
        Ok(JsValue::Number(value as f64))
    }

    fn visit_u64<E>(self, value: u64) -> Result<JsValue, E> {
        Ok(JsValue::Number(value as f64))
    }

    fn visit_f64<E>(self, value: f64) -> Result<JsValue, E> {
        Ok(JsValue::Number(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<JsValue, E> {
        Ok(JsValue::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<JsValue, E> {
        Ok(JsValue::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<JsValue, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(JsValue::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<JsValue, A::Error> {
        let mut object = JsObject::default();
        while let Some((key, value)) = map.next_entry::<String, JsValue>()? {
            object.insert(key, value);
        }
        Ok(JsValue::Object(object))
    }
}

#[cfg(test)]
mod tests {
    use super::{JsValue, js_display};

    fn parse(text: &str) -> JsValue {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn numbers_compare_by_value_and_keys_by_set() {
        assert!(parse("3").same_json(&parse("3.0")));
        assert!(parse("-0").same_json(&parse("0")));
        assert!(parse("1e2").same_json(&parse("100")));
        assert!(!parse("3").same_json(&parse("\"3\"")));
        assert!(!parse("550").same_json(&parse("\"550\"")));
        assert!(
            parse(r#"{"a":1,"b":[1,{"c":null}]}"#)
                .same_json(&parse(r#"{"b":[1.0,{"c":null}],"a":1}"#))
        );
        assert!(!parse(r#"{"a":1}"#).same_json(&parse(r#"{"a":1,"b":2}"#)));
        assert!(!parse(r#"{"a":1,"b":2}"#).same_json(&parse(r#"{"a":1}"#)));
        assert!(!parse("[1,2]").same_json(&parse("[2,1]")));
        assert!(!parse("null").same_json(&parse("false")));
    }

    #[test]
    fn repeated_keys_keep_their_first_place_and_last_value() {
        let JsValue::Object(object) = parse(r#"{"a":1,"b":2,"a":3}"#) else {
            panic!("an object parses as an object");
        };
        let entries: Vec<(&str, &JsValue)> = object.iter().collect();
        assert_eq!(
            entries,
            [("a", &JsValue::Number(3.0)), ("b", &JsValue::Number(2.0))]
        );
    }

    #[test]
    fn display_follows_template_literals() {
        assert_eq!(js_display(None), "undefined");
        assert_eq!(js_display(Some(&parse("\"x\""))), "x");
        assert_eq!(js_display(Some(&parse("3.0"))), "3");
        assert_eq!(js_display(Some(&parse("2.5"))), "2.5");
        assert_eq!(js_display(Some(&parse("[1,null,\"a\"]"))), "1,,a");
        assert_eq!(js_display(Some(&parse("{}"))), "[object Object]");
    }
}
