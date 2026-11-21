use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Optional page-metadata filters supplied in a plugin manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchFilterSchema {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub fields: Vec<SearchField>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Choice,
    NumberRange,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchField {
    pub attribute: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: FieldType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl SearchFilterSchema {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .profile
            .as_deref()
            .is_some_and(|profile| !valid_key(profile))
        {
            return Err("invalid search filter profile");
        }
        if self.fields.is_empty() || self.fields.len() > 32 {
            return Err("search filters require between 1 and 32 fields");
        }
        let mut attributes = HashSet::new();
        for field in &self.fields {
            field.validate()?;
            if !attributes.insert(&field.attribute) {
                return Err("duplicate search filter attribute");
            }
        }
        Ok(())
    }
}

impl SearchField {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_key(&self.attribute) || !display_text(&self.label, 96) {
            return Err("invalid search filter attribute or label");
        }
        if self
            .unit
            .as_deref()
            .is_some_and(|unit| self.kind != FieldType::NumberRange || !display_text(unit, 24))
        {
            return Err("only numeric search filters can declare a unit");
        }
        Ok(())
    }
}

fn valid_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.-".contains(&byte)
        })
        && value.as_bytes()[0].is_ascii_alphanumeric()
}

fn display_text(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.chars().count() <= max
        && !value.chars().any(char::is_control)
}
