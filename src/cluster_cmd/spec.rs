//! Merge submission overrides while the JSON decoder can still see repeated keys.
use std::{collections::BTreeSet, fmt};

use anyhow::{Context, Result};
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, Visitor};
use serde_json::{Map, Value};

use crate::mailbox::TaskSpec;

pub(super) fn apply(defaults: TaskSpec, bytes: &[u8]) -> Result<TaskSpec> {
    // TaskSpec serializes every configurable field, even when its value is null.
    let mut spec = serde_json::to_value(defaults)?;
    let fields = spec.as_object_mut().context("expected a job spec object")?;
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    Overrides { section: "", fields }.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(serde_json::from_value(spec)?)
}

struct Overrides<'a> {
    section: &'a str,
    fields: &'a mut Map<String, Value>,
}

impl<'de> DeserializeSeed<'de> for Overrides<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Overrides<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<(), M::Error> {
        let mut seen = BTreeSet::new();
        while let Some(key) = input.next_key::<String>()? {
            let path = || if self.section.is_empty() { key.clone() } else { format!("{}.{key}", self.section) };
            if !seen.insert(key.clone()) {
                return Err(M::Error::custom(format!("duplicate field `{}`", path())));
            }
            if self.section == "env" {
                self.fields.insert(key, Value::String(input.next_value()?));
            } else if let Some(field) = self.fields.get_mut(&key) {
                if let Some(fields) = field.as_object_mut() {
                    input.next_value_seed(Overrides { section: &key, fields })?;
                } else {
                    *field = input.next_value()?;
                }
            } else {
                return Err(M::Error::custom(format!("unknown field `{}`", path())));
            }
        }
        Ok(())
    }
}
