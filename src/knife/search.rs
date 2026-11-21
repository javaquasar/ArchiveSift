use super::identity;
use crate::models::{BladeRange, KnifeFilters, KnifeKind};

pub(crate) const LENGTH: &str = "blade_length_mm";
pub(crate) const THICKNESS: &str = "blade_thickness_mm";
pub(crate) const LENGTH_INCHES: &str = "blade_length_inches";
pub(crate) const THICKNESS_INCHES: &str = "blade_thickness_inches";
pub(crate) const LENGTH_FIELD: &str = "knife.blade_length";
pub(crate) const THICKNESS_FIELD: &str = "knife.blade_thickness";

impl BladeRange {
    pub(crate) fn is_set(&self) -> bool {
        !self.min.trim().is_empty() || !self.max.trim().is_empty()
    }

    pub(crate) fn bounds(&self) -> Result<(Option<f64>, Option<f64>), &'static str> {
        let parse = |text: &str| {
            let text = text.trim();
            if text.is_empty() {
                Ok(None)
            } else {
                decimal(text)
                    .map(Some)
                    .ok_or("Enter a non-negative number in millimeters.")
            }
        };
        let (min, max) = (parse(&self.min)?, parse(&self.max)?);
        if min.zip(max).is_some_and(|(min, max)| min > max) {
            return Err("The minimum must be less than or equal to the maximum.");
        }
        Ok((min, max))
    }
}

impl KnifeFilters {
    pub(crate) fn count(&self) -> usize {
        usize::from(!self.steel.trim().is_empty())
            + usize::from(self.kind.is_some())
            + usize::from(self.length.is_set())
            + usize::from(self.thickness.is_set())
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.length
            .bounds()
            .map_err(|error| format!("Blade length. {error}"))?;
        self.thickness
            .bounds()
            .map_err(|error| format!("Blade thickness. {error}"))?;
        Ok(())
    }
}

fn decimal(text: &str) -> Option<f64> {
    if !text
        .chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | ','))
    {
        return None;
    }
    let value: f64 = text.replace(',', ".").parse().ok()?;
    value.is_finite().then_some(value)
}

fn measurement(value: &str, default_unit: &str) -> Option<f64> {
    let value = value.trim();
    if let Some(metric) = value
        .split_once('(')
        .and_then(|(_, tail)| tail.split_once(')'))
        .map(|(metric, _)| metric.trim())
        .filter(|metric| metric.ends_with("mm") || metric.ends_with("мм"))
    {
        if let Some(value) = measurement(metric, "mm") {
            return Some(value);
        }
    }
    let end = value
        .find(|ch: char| !ch.is_ascii_digit() && !matches!(ch, '.' | ','))
        .unwrap_or(value.len());
    let number = decimal(&value[..end]).filter(|&number| number > 0.0)?;
    let unit = value[end..]
        .trim_start()
        .split([' ', '\u{a0}', '/', '(', ';'])
        .next()?
        .to_lowercase();
    let unit = if unit.is_empty() { default_unit } else { &unit };
    let converted = match unit {
        "mm" | "мм" => return Some(number),
        "cm" | "см" => number * 10.0,
        "in" | "inch" | "inches" | "\"" | "″" => number * 25.4,
        _ => return None,
    };
    // Keep unit conversion noise out of exact range boundaries.
    let millionths = converted * 1_000_000.0;
    let millimeters = millionths.round() / 1_000_000.0;
    (millimeters.is_finite() && millimeters > 0.0).then_some(millimeters)
}

#[derive(Default)]
pub(crate) struct BladeSpecifications {
    category: Option<KnifeKind>,
    specified_kind: Option<KnifeKind>,
    accessory: bool,
    folding_mechanism: bool,
    sheath: bool,
    length: Option<f64>,
    thickness: Option<f64>,
    length_from_inches: Option<f64>,
    thickness_from_inches: Option<f64>,
    length_from_specs: Option<f64>,
    thickness_from_specs: Option<f64>,
}

impl BladeSpecifications {
    pub(crate) fn record(&mut self, kind: &str, value: &str) {
        match kind {
            "category" | "knife_type" => {
                self.category = self.category.or_else(|| classify(value));
                self.accessory |= matches!(identity(value).as_str(), "accessory" | "accessories");
            }
            LENGTH | LENGTH_FIELD => self.length = self.length.or_else(|| measurement(value, "mm")),
            THICKNESS | THICKNESS_FIELD => {
                self.thickness = self.thickness.or_else(|| measurement(value, "mm"))
            }
            LENGTH_INCHES => {
                self.length_from_inches =
                    self.length_from_inches.or_else(|| measurement(value, "in"))
            }
            THICKNESS_INCHES => {
                self.thickness_from_inches = self
                    .thickness_from_inches
                    .or_else(|| measurement(value, "in"))
            }
            "technical_details" => self.record_details(value),
            _ => {}
        }
    }

    fn record_details(&mut self, details: &str) {
        for (label, value) in details
            .split(['\n', ';'])
            .filter_map(|line| line.split_once(':'))
        {
            let label = identity(label);
            match label.as_str() {
                "blade length"
                | "длина клинка"
                | "klingenlänge"
                | "terän pituus"
                | "lunghezza lama" => {
                    self.length_from_specs =
                        self.length_from_specs.or_else(|| measurement(value, "mm"));
                }
                "blade thickness"
                | "толщина клинка"
                | "толщина обуха"
                | "klingenstärke"
                | "klingendicke"
                | "terän paksuus"
                | "spessore lama" => {
                    self.thickness_from_specs = self
                        .thickness_from_specs
                        .or_else(|| measurement(value, "mm"));
                }
                "knife type" | "тип ножа" | "messertyp" | "type" => {
                    self.specified_kind = self.specified_kind.or_else(|| classify(value));
                }
                "locking mechanism" | "opening mechanism" | "механизм открывания" | "тип замка" =>
                {
                    self.folding_mechanism |= meaningful_spec(value);
                }
                "sheath" | "ножны" | "scheide" => self.sheath |= meaningful_spec(value),
                _ => {}
            }
        }
    }

    pub(crate) fn kind(&self, title: &str) -> Option<KnifeKind> {
        if self.accessory {
            return None;
        }
        self.category
            .or(self.specified_kind)
            .or_else(|| classify(title))
            .or(self.folding_mechanism.then_some(KnifeKind::Folding))
            .or((self.sheath && self.blade_length().is_some()).then_some(KnifeKind::Fixed))
    }

    pub(crate) fn blade_length(&self) -> Option<f64> {
        self.length
            .or(self.length_from_inches)
            .or(self.length_from_specs)
    }

    pub(crate) fn blade_thickness(&self) -> Option<f64> {
        self.thickness
            .or(self.thickness_from_inches)
            .or(self.thickness_from_specs)
    }

    pub(crate) fn matches(&self, title: &str, filters: &KnifeFilters) -> bool {
        if filters
            .kind
            .is_some_and(|kind| self.kind(title) != Some(kind))
        {
            return false;
        }
        matches_range(self.blade_length(), &filters.length)
            && matches_range(self.blade_thickness(), &filters.thickness)
    }
}

fn meaningful_spec(value: &str) -> bool {
    !matches!(
        identity(value).as_str(),
        "" | "-" | "—" | "–" | "no" | "none" | "n/a" | "нет"
    )
}

fn matches_range(measurement: Option<f64>, range: &BladeRange) -> bool {
    if !range.is_set() {
        return true;
    }
    let Ok((min, max)) = range.bounds() else {
        return false;
    };
    measurement.is_some_and(|value| {
        min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max)
    })
}

fn classify(value: &str) -> Option<KnifeKind> {
    let lower = value.to_lowercase();
    let words = lower
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let words = format!(" {words} ");
    let includes = |terms: &[&str]| terms.iter().any(|term| words.contains(term));
    if includes(&[
        " kitchen ",
        " chef knife ",
        " chef s knife ",
        " santoku ",
        " nakiri ",
        " gyuto ",
        " кухонный ",
        " кухонные ",
        " поварской ",
        " küchenmesser ",
        " keittiöveitsi ",
    ]) {
        Some(KnifeKind::Kitchen)
    } else if includes(&[
        " folding ",
        " folder ",
        " pocket knife ",
        " pocketknife ",
        " складной ",
        " складные ",
        " klappmesser ",
        " taschenmesser ",
        " kääntöveitsi ",
        " coltello pieghevole ",
    ]) {
        Some(KnifeKind::Folding)
    } else if includes(&[
        " fixed ",
        " нескладной ",
        " нескладные ",
        " с фиксированным клинком ",
        " feststehend ",
        " feststehendes ",
        " kiinteäteräinen ",
        " lama fissa ",
    ]) {
        Some(KnifeKind::Fixed)
    } else {
        None
    }
}
