use crate::models::{RatingOptions, RatingSort};
use eframe::egui;

pub(super) fn sort_label(sort: RatingSort) -> &'static str {
    match sort {
        RatingSort::Newest => "Newest first",
        RatingSort::Highest => "Highest rating",
        RatingSort::Lowest => "Lowest rating",
    }
}

pub(super) fn search_controls(ui: &mut egui::Ui, rating: &mut RatingOptions) {
    egui::ComboBox::from_id_salt("rating_sort")
        .width(76.0)
        .selected_text(match rating.sort {
            RatingSort::Newest => "Newest",
            RatingSort::Highest => "High rating",
            RatingSort::Lowest => "Low rating",
        })
        .show_ui(ui, |ui| {
            ui.set_min_width(105.0);
            for sort in [RatingSort::Newest, RatingSort::Highest, RatingSort::Lowest] {
                ui.selectable_value(&mut rating.sort, sort, sort_label(sort));
            }
        })
        .response
        .on_hover_text("Sort results");
    egui::ComboBox::from_id_salt("minimum_rating")
        .width(56.0)
        .selected_text(
            rating
                .minimum
                .map_or_else(|| "Min ★".into(), |stars| format!("{stars}★+")),
        )
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut rating.minimum, None, "Any");
            for stars in 1..=5 {
                ui.selectable_value(&mut rating.minimum, Some(stars), format!("{stars}★"));
            }
        })
        .response
        .on_hover_text("Minimum rating");
}

pub(super) fn result_stars(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash,
    label: &str,
    rating: Option<u8>,
    enabled: bool,
) -> Option<Option<u8>> {
    ui.push_id(id, |ui| {
        ui.add_enabled_ui(enabled, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                star_buttons(ui, label, rating, true)
                    .map(|stars| (rating != Some(stars)).then_some(stars))
            })
            .inner
        })
        .inner
    })
    .inner
}

pub(super) fn edit_stars(
    ui: &mut egui::Ui,
    label: &str,
    rating: Option<u8>,
    enabled: bool,
) -> Option<Option<u8>> {
    let mut change = None;
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(label);
            change = star_buttons(ui, label, rating, false)
                .filter(|&stars| rating != Some(stars))
                .map(Some);
            if rating.is_some() && ui.small_button("Clear rating").clicked() {
                change = Some(None);
            }
        });
    });
    change
}

fn star_buttons(ui: &mut egui::Ui, label: &str, rating: Option<u8>, inline: bool) -> Option<u8> {
    let mut clicked = None;
    for stars in 1..=5 {
        let glyph = if stars <= rating.unwrap_or(0) {
            "★"
        } else {
            "☆"
        };
        let tooltip = if inline && rating == Some(stars) {
            format!("{label} · Click to clear")
        } else {
            format!("{label} · Set to {stars} of 5")
        };
        if ui
            .add(egui::Button::new(glyph).small().frame(!inline))
            .on_hover_text(tooltip)
            .clicked()
        {
            clicked = Some(stars);
        }
    }
    clicked
}
