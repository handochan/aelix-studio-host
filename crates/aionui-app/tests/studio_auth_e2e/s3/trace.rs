//! The contract's traces and the names that only the Host can assign.
use super::*;
use sha2::{Digest, Sha256};

/// Byte-for-byte copy of `tests/fixtures/studio-93-s3-v1.json` in
/// aelix-acp@2fca8d21b7b02635164274da3bb7e0aa159dc5cc. The contract is
/// `docs/studio-93-s3-contract.md` at the same commit.
const CONTRACT: &str = include_str!("../../fixtures/studio-93-s3-v1.json");
const SHA256: &str = "e91692d9b87429274493e9060cae0c095397825a2b806c86d0a1a86ddcc8eaa2";

/// Every trace in file order, with its data constructors expanded.
pub(super) fn contract() -> Vec<Value> {
    assert_eq!(format!("{:x}", Sha256::digest(CONTRACT)), SHA256);
    let raw: Vec<Value> = serde_json::from_str(CONTRACT).unwrap();
    let mut traces: Vec<Value> = Vec::new();
    for trace in raw {
        let trace = expand(trace, &traces);
        traces.push(trace);
    }
    traces
}

pub(super) fn trace(id: &str) -> Value {
    contract()
        .into_iter()
        .find(|trace| trace["id"] == id)
        .unwrap_or_else(|| panic!("no trace {id}"))
}

fn expand(value: Value, done: &[Value]) -> Value {
    match value {
        Value::Array(items) => items.into_iter().map(|item| expand(item, done)).collect(),
        Value::Object(fields) => {
            if let Some(reference) = fields.get("$fixture") {
                let (id, pointer) = reference.as_str().unwrap().split_once('#').unwrap();
                let source = done.iter().find(|trace| trace["id"] == id).unwrap();
                return source.pointer(pointer).unwrap().clone();
            }
            if let Some(fill) = fields.get("$utf8Fill") {
                let unit = fill["unit"].as_str().unwrap();
                let count = usize::try_from(fill["count"].as_u64().unwrap()).unwrap();
                return json!(unit.repeat(count) + fill["asciiTail"].as_str().unwrap());
            }
            if let Some(run) = fields.get("$textRun") {
                let first = run["first"].as_u64().unwrap();
                return (first..first + run["count"].as_u64().unwrap())
                    .map(|seq| {
                        let text = &run[if seq % 2 == 1 { "odd" } else { "even" }];
                        json!({"event":"text","data":{"id":run["id"],"seq":seq,"epoch":run["epoch"],"text":text}})
                    })
                    .collect();
            }
            fields
                .into_iter()
                .map(|(key, item)| (key, expand(item, done)))
                .collect()
        }
        value => value,
    }
}

/// The example names of values the Host mints, and what it minted.
#[derive(Default)]
pub(super) struct Names(HashMap<String, String>);

impl Names {
    fn assigned_by_host(name: &str) -> bool {
        [
            "b-",
            "c-",
            "p-",
            "turn-",
            "owner-",
            "studio-manual-",
            "notice-msg",
            "late-msg",
            "message-",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    }

    pub(super) fn set(&mut self, name: &str, value: &str) {
        self.0.insert(name.into(), value.into());
    }

    pub(super) fn get(&self, name: &str) -> &str {
        self.0
            .get(name)
            .unwrap_or_else(|| panic!("the Host has not assigned {name} yet"))
    }

    /// The trace's value as this run spells it. A name that the Host never
    /// assigned is one that a peer made up.
    pub(super) fn fill(&self, value: &Value) -> Value {
        match value {
            Value::String(name) => json!(self.0.get(name).unwrap_or(name)),
            Value::Array(items) => items.iter().map(|item| self.fill(item)).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| (key.clone(), self.fill(item)))
                .collect(),
            value => value.clone(),
        }
    }

    /// Require `actual` to be exactly the trace's value. A name seen for the
    /// first time takes the Host's value, which no other name may share.
    pub(super) fn check(&mut self, expected: &Value, actual: &Value) -> Result<(), String> {
        let differs = || Err(format!("expected {expected}\n  actual {actual}"));
        match (expected, actual) {
            (Value::String(name), Value::String(value)) if Self::assigned_by_host(name) => {
                if let Some(known) = self.0.get(name) {
                    return if known == value { Ok(()) } else { differs() };
                }
                if value.is_empty() || self.0.values().any(|other| other == value) {
                    return differs();
                }
                self.set(name, value);
                Ok(())
            }
            (Value::Array(expected_items), Value::Array(items)) => {
                if expected_items.len() != items.len() {
                    return differs();
                }
                expected_items
                    .iter()
                    .zip(items)
                    .try_for_each(|(expected, actual)| self.check(expected, actual))
            }
            (Value::Object(expected_fields), Value::Object(fields)) => {
                if expected_fields.len() != fields.len() || expected_fields.keys().any(|key| !fields.contains_key(key))
                {
                    return differs();
                }
                expected_fields.iter().try_for_each(|(key, expected)| {
                    self.check(expected, &fields[key])
                        .map_err(|error| format!("{key}: {error}"))
                })
            }
            _ if expected == actual => Ok(()),
            _ => differs(),
        }
    }
}
