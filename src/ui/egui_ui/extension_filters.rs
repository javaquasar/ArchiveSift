use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};

use archive_sift_scraper_api::search_filters::{FieldType, SearchField};
use eframe::egui;

use super::app_window::{filter_chip, suggestion_choice};
use super::background_executor::spawn_background;
use crate::db::Database;
use crate::knife::identity;
use crate::models::{ExtensionFilterScope, ExtensionFilterValue, ExtensionSearchFilter};

type Choices = HashMap<String, Vec<String>>;

#[derive(Default)]
pub(super) struct ExtensionFiltersUi {
    scope: Option<ExtensionFilterScope>,
    fields: Vec<ExtensionSearchFilter>,
    choices: Option<Result<Choices, String>>,
    receiver: Option<Receiver<Result<Choices, String>>>,
}

impl ExtensionFiltersUi {
    pub(super) fn sync(&mut self, scope: Option<ExtensionFilterScope>, fields: Vec<SearchField>) {
        if self.scope == scope && self.fields.iter().map(|filter| &filter.field).eq(&fields) {
            return;
        }
        if self.scope != scope {
            self.fields.clear();
            self.scope = scope;
        }
        let old = std::mem::take(&mut self.fields);
        self.fields = fields
            .into_iter()
            .map(|field| {
                if let Some(previous) = old.iter().find(|filter| filter.field == field) {
                    previous.clone()
                } else {
                    ExtensionSearchFilter::empty(field)
                }
            })
            .collect();
        self.invalidate_options();
    }

    pub(super) fn invalidate_options(&mut self) {
        self.choices = None;
        self.receiver = None;
    }

    pub(super) fn clear_values(&mut self) {
        for filter in &mut self.fields {
            *filter = ExtensionSearchFilter::empty(filter.field.clone());
        }
    }

    pub(super) fn active(&self) -> Vec<ExtensionSearchFilter> {
        self.fields
            .iter()
            .filter(|filter| filter.is_set())
            .cloned()
            .collect()
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        self.fields
            .iter()
            .try_for_each(ExtensionSearchFilter::validate)
    }

    fn load_options(&mut self, ui: &egui::Ui, database_path: &str) {
        if let Some(result) =
            self.receiver
                .as_ref()
                .and_then(|receiver| match receiver.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err("Could not load filter choices.".into()))
                    }
                })
        {
            self.choices = Some(result);
            self.receiver = None;
        }
        if self.choices.is_some() || self.receiver.is_some() {
            return;
        }
        let Some(scope) = self.scope.clone() else {
            return;
        };
        let fields: Vec<_> = self
            .fields
            .iter()
            .map(|filter| &filter.field)
            .filter(|field| field.kind == FieldType::Choice)
            .cloned()
            .collect();
        if fields.is_empty() {
            return;
        }
        let database = Database::new(database_path);
        let ctx = ui.ctx().clone();
        let (tx, rx) = mpsc::sync_channel(1);
        match spawn_background(move || {
            let choices = database
                .extension_filter_options(&scope, &fields)
                .map_err(|error| error.to_string());
            let _ = tx.send(choices);
            ctx.request_repaint();
        }) {
            Ok(()) => self.receiver = Some(rx),
            Err(error) => self.choices = Some(Err(error)),
        }
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui, database_path: &str) {
        if self.fields.is_empty() {
            return;
        }
        self.load_options(ui, database_path);
        ui.group(|ui| {
            ui.label("Extension filters");
            for filter in &mut self.fields {
                let id = egui::Id::new(&filter.field.attribute);
                ui.push_id(id, |ui| {
                    let label = &filter.field.label;
                    match &mut filter.value {
                        ExtensionFilterValue::Choice(value) => {
                            let options = self
                                .choices
                                .as_ref()
                                .and_then(|result| result.as_ref().ok())
                                .and_then(|options| options.get(&filter.field.attribute))
                                .map(Vec::as_slice)
                                .unwrap_or_default();
                            choice_input(ui, label, "Choose", value, options);
                        }
                        ExtensionFilterValue::NumberRange { min, max } => {
                            let label = filter
                                .field
                                .unit
                                .as_ref()
                                .map_or_else(|| label.clone(), |unit| format!("{label} ({unit})"));
                            range_input(ui, &label, min, max);
                        }
                    }
                    if let Err(error) = filter.validate() {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                });
            }
            if let Some(Err(error)) = &self.choices {
                ui.weak(error);
            }
        });
    }

    pub(super) fn render_chips(
        &mut self,
        ui: &mut egui::Ui,
        applied: &[ExtensionSearchFilter],
        remaining: &mut usize,
    ) -> bool {
        let mut removed = false;
        for filter in applied.iter().filter(|filter| filter.is_set()) {
            let text = match &filter.value {
                ExtensionFilterValue::Choice(value) => value.clone(),
                ExtensionFilterValue::NumberRange { min, max } => {
                    let range = match (min.trim(), max.trim()) {
                        ("", max) => format!("≤ {max}"),
                        (min, "") => format!("≥ {min}"),
                        (min, max) => format!("{min}–{max}"),
                    };
                    match &filter.field.unit {
                        Some(unit) => format!("{range} {unit}"),
                        None => range,
                    }
                }
            };
            if filter_chip(ui, &filter.field.label, &text, remaining) {
                if let Some(draft) = self
                    .fields
                    .iter_mut()
                    .find(|draft| draft.field == filter.field)
                {
                    *draft = ExtensionSearchFilter::empty(filter.field.clone());
                    removed = true;
                }
            }
        }
        removed
    }
}

pub(super) fn choice_input(
    ui: &mut egui::Ui,
    label: &str,
    choose: &str,
    value: &mut String,
    options: &[String],
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.add(
            egui::TextEdit::singleline(value)
                .desired_width(126.0)
                .hint_text("Any"),
        );
        egui::ComboBox::from_id_salt(("choice_facet", label))
            .selected_text(choose)
            .height(260.0)
            .show_ui(ui, |ui| {
                if ui.selectable_label(value.is_empty(), "Any").clicked() {
                    value.clear();
                }
                for option in options {
                    if ui.selectable_label(value == option, option).clicked() {
                        value.clone_from(option);
                    }
                }
            });
    });
    let term = identity(value);
    if term.is_empty() || options.iter().any(|option| identity(option) == term) {
        return;
    }
    let suggestions: Vec<String> = options
        .iter()
        .filter(|option| identity(option).contains(&term))
        .take(8)
        .cloned()
        .collect();
    if let Some(choice) = suggestion_choice(ui, &suggestions) {
        *value = choice;
    }
}

pub(super) fn range_input(ui: &mut egui::Ui, label: &str, min: &mut String, max: &mut String) {
    ui.push_id(label, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(label);
            ui.add(
                egui::TextEdit::singleline(min)
                    .desired_width(53.0)
                    .hint_text("Min"),
            );
            ui.add(
                egui::TextEdit::singleline(max)
                    .desired_width(53.0)
                    .hint_text("Max"),
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_filter_ui_renders_declarations_and_clears_values_on_scope_change() {
        let field = SearchField {
            attribute: "mass".into(),
            label: "Catalog mass".into(),
            kind: FieldType::NumberRange,
            unit: Some("g".into()),
        };
        let mut form = ExtensionFiltersUi::default();
        let source = Some(ExtensionFilterScope::Site("example".into()));
        form.sync(source.clone(), vec![field.clone()]);
        form.fields[0].value = ExtensionFilterValue::NumberRange {
            min: "2,5".into(),
            max: String::new(),
        };
        form.sync(source, vec![field.clone()]);
        assert_eq!(form.active().len(), 1);
        let context = egui::Context::default();
        let output = context.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| form.render(ui, ":memory:"));
        });
        assert!(output.shapes.iter().any(|shape| matches!(
            &shape.shape, egui::Shape::Text(text) if text.galley.job.text == "Catalog mass (g)"
        )));
        form.sync(
            Some(ExtensionFilterScope::Profile("example-group".into())),
            vec![field],
        );
        assert!(form.active().is_empty());
        form.sync(None, vec![]);
        assert!(form.fields.is_empty());
    }
}
