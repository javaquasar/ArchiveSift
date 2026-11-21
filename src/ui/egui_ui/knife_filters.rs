use eframe::egui;

use super::app_window::filter_chip;
use super::extension_filters::{choice_input, range_input};
use crate::db::KnifeFilterOptions;
use crate::models::{BladeRange, KnifeFilters, KnifeKind};

pub(super) fn render(
    ui: &mut egui::Ui,
    brand: &mut String,
    filters: &mut KnifeFilters,
    options: &KnifeFilterOptions,
) {
    choice_input(ui, "Brand", "Choose brand", brand, &options.brands);
    choice_input(
        ui,
        "Steel",
        "Choose steel",
        &mut filters.steel,
        &options.steels,
    );
    ui.horizontal(|ui| {
        ui.label("Knife type");
        egui::ComboBox::from_id_salt("knife_type")
            .selected_text(filters.kind.map_or("Any type", KnifeKind::label))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut filters.kind, None, "Any type");
                for kind in KnifeKind::ALL {
                    ui.selectable_value(&mut filters.kind, Some(kind), kind.label());
                }
            });
    });
    range_input(
        ui,
        "Blade length (mm)",
        &mut filters.length.min,
        &mut filters.length.max,
    );
    range_input(
        ui,
        "Blade thickness (mm)",
        &mut filters.thickness.min,
        &mut filters.thickness.max,
    );
    if let Err(error) = filters.validate() {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
}

pub(super) fn render_chips(
    ui: &mut egui::Ui,
    applied: &KnifeFilters,
    draft: &mut KnifeFilters,
    remaining: &mut usize,
) -> bool {
    let mut removed = false;
    if !applied.steel.trim().is_empty() && filter_chip(ui, "Steel", &applied.steel, remaining) {
        draft.steel.clear();
        removed = true;
    }
    if let Some(kind) = applied.kind {
        if filter_chip(ui, "Knife type", kind.label(), remaining) {
            draft.kind = None;
            removed = true;
        }
    }
    for (label, range, draft) in [
        ("Blade length", &applied.length, &mut draft.length),
        ("Blade thickness", &applied.thickness, &mut draft.thickness),
    ] {
        let value = match (range.min.trim(), range.max.trim()) {
            ("", "") => continue,
            ("", max) => format!("≤ {max} mm"),
            (min, "") => format!("≥ {min} mm"),
            (min, max) => format!("{min}–{max} mm"),
        };
        if filter_chip(ui, label, &value, remaining) {
            *draft = BladeRange::default();
            removed = true;
        }
    }
    removed
}
