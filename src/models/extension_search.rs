use crate::knife::search::{LENGTH_FIELD, THICKNESS_FIELD};
use archive_sift_scraper_api::search_filters::{FieldType, SearchField};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExtensionFilterScope {
    Site(String),
    Profile(String),
}

impl ExtensionFilterScope {
    pub(crate) fn from_source(site: &str, profile: &str) -> Option<Self> {
        if !profile.trim().is_empty() {
            Some(Self::Profile(profile.trim().to_ascii_lowercase()))
        } else if !site.trim().is_empty() {
            Some(Self::Site(site.trim().into()))
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionSearchFilter {
    pub field: SearchField,
    pub value: ExtensionFilterValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionFilterValue {
    Choice(String),
    NumberRange { min: String, max: String },
}

impl ExtensionSearchFilter {
    pub(crate) fn empty(field: SearchField) -> Self {
        let value = match field.kind {
            FieldType::Choice => ExtensionFilterValue::Choice(String::new()),
            FieldType::NumberRange => ExtensionFilterValue::NumberRange {
                min: String::new(),
                max: String::new(),
            },
        };
        Self { field, value }
    }

    pub(crate) fn is_set(&self) -> bool {
        match &self.value {
            ExtensionFilterValue::Choice(value) => !value.trim().is_empty(),
            ExtensionFilterValue::NumberRange { min, max } => {
                !min.trim().is_empty() || !max.trim().is_empty()
            }
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.field.validate().map_err(str::to_owned)?;
        match (&self.value, self.field.kind) {
            (ExtensionFilterValue::Choice(_), FieldType::Choice) => Ok(()),
            (ExtensionFilterValue::NumberRange { min, max }, FieldType::NumberRange) => self
                .number_bounds(min, max)
                .map(|_| ())
                .map_err(|error| format!("{}. {error}", self.field.label)),
            _ => Err("The filter value does not match its declared type.".into()),
        }
    }

    pub(crate) fn number_bounds(
        &self,
        min: &str,
        max: &str,
    ) -> Result<(Option<f64>, Option<f64>), &'static str> {
        match self.field.attribute.as_str() {
            LENGTH_FIELD | THICKNESS_FIELD => super::BladeRange {
                min: min.into(),
                max: max.into(),
            }
            .bounds(),
            _ => range_bounds(min, max),
        }
    }
}

pub(crate) fn parse_number(value: &str) -> Option<f64> {
    let value: f64 = value.trim().replace(',', ".").parse().ok()?;
    value.is_finite().then_some(value)
}

pub(crate) fn range_bounds(
    min: &str,
    max: &str,
) -> Result<(Option<f64>, Option<f64>), &'static str> {
    let parse = |value: &str| {
        if value.trim().is_empty() {
            Ok(None)
        } else {
            parse_number(value)
                .map(Some)
                .ok_or("Enter a finite number.")
        }
    };
    let (min, max) = (parse(min)?, parse(max)?);
    if min.zip(max).is_some_and(|(min, max)| min > max) {
        return Err("The minimum must be less than or equal to the maximum.");
    }
    Ok((min, max))
}
