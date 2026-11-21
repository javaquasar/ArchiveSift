use std::collections::HashMap;

use archive_sift_scraper_api::search_filters::{FieldType, SearchField};
use rusqlite::functions::FunctionFlags;
use rusqlite::{params, Connection};

use super::{Database, NumberField, CATALOG_PROFILE_FILTER};
use crate::models::{
    parse_search_number, BladeRange, ExtensionFilterScope, ExtensionFilterValue, KnifeFilters,
    SearchQuery,
};
use crate::AppResult;

pub(super) fn append_filters(
    connection: &Connection,
    sql: &mut String,
    params: &mut Vec<String>,
    query: &SearchQuery,
) -> AppResult<()> {
    let active = query
        .extension_filters
        .iter()
        .filter(|filter| filter.is_set());
    if active.clone().next().is_none() {
        return Ok(());
    }
    if ExtensionFilterScope::from_source(
        query.site_key.as_deref().unwrap_or_default(),
        query.catalog_profile.as_deref().unwrap_or_default(),
    )
    .is_none()
    {
        return Err("Select a site or catalog group before using extension filters.".into());
    }
    let mut legacy_numeric_parser = false;
    for filter in active {
        filter.validate()?;
        let field = &filter.field.attribute;
        match &filter.value {
            ExtensionFilterValue::Choice(value) => {
                append_attribute_subquery(sql, params, field);
                sql.push_str(" AND a.normalized_value = ?)");
                params.push(value.trim().to_ascii_lowercase());
            }
            ExtensionFilterValue::NumberRange { min, max } => {
                let number_field = NumberField::attribute(field);
                let bounds = filter.number_bounds(min, max)?;
                if number_field.is_ready(connection)? {
                    number_field.append_range(sql, params, bounds);
                    continue;
                }
                if matches!(
                    number_field,
                    NumberField::BladeLength | NumberField::BladeThickness
                ) {
                    let mut knife = KnifeFilters::default();
                    let range = if number_field == NumberField::BladeLength {
                        &mut knife.length
                    } else {
                        &mut knife.thickness
                    };
                    *range = BladeRange {
                        min: min.clone(),
                        max: max.clone(),
                    };
                    let pages = super::knife::matching_pages(connection, &knife)?;
                    sql.push_str(" AND source_pages.id IN (SELECT value FROM json_each(?))");
                    params.push(serde_json::to_string(&pages)?);
                    continue;
                }

                if !legacy_numeric_parser {
                    connection.create_scalar_function(
                        "extension_filter_number",
                        1,
                        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
                        |ctx| Ok(parse_search_number(ctx.get_raw(0).as_str()?)),
                    )?;
                    legacy_numeric_parser = true;
                }
                append_attribute_subquery(sql, params, field);
                let (min, max) = bounds;
                if let Some(min) = min {
                    sql.push_str(" AND extension_filter_number(a.value) >= CAST(? AS REAL)");
                    params.push(min.to_string());
                }
                if let Some(max) = max {
                    sql.push_str(" AND extension_filter_number(a.value) <= CAST(? AS REAL)");
                    params.push(max.to_string());
                }
                sql.push(')');
            }
        }
    }
    Ok(())
}

fn append_attribute_subquery(sql: &mut String, params: &mut Vec<String>, field: &str) {
    sql.push_str(
        " AND source_pages.id IN (
            SELECT pa.page_id FROM attributes a
            JOIN page_attributes pa ON pa.attribute_id = a.id
            WHERE a.kind = ?",
    );
    params.push(field.to_owned());
}

impl Database {
    pub(crate) fn extension_filter_options(
        &self,
        scope: &ExtensionFilterScope,
        fields: &[SearchField],
    ) -> AppResult<HashMap<String, Vec<String>>> {
        let connection = self.connect()?;
        let (condition, scope_key) = match scope {
            ExtensionFilterScope::Site(site) => (" AND source_pages.site_key = ?", site),
            ExtensionFilterScope::Profile(profile) => (CATALOG_PROFILE_FILTER, profile),
        };
        let mut statement = connection.prepare_cached(&format!(
            "SELECT MIN(a.value)
             FROM attributes a JOIN page_attributes pa ON pa.attribute_id = a.id
             JOIN source_pages ON source_pages.id = pa.page_id
             WHERE a.kind = ? AND a.normalized_value <> '' {condition}
             GROUP BY a.normalized_value ORDER BY a.normalized_value LIMIT 500"
        ))?;
        let mut options = HashMap::new();
        for field in fields
            .iter()
            .filter(|field| field.kind == FieldType::Choice)
        {
            let values = statement
                .query_map(params![field.attribute, scope_key], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            options.insert(field.attribute.clone(), values);
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ExtensionSearchFilter, MetadataAttribute, ScrapedImage, ScrapedItem};

    #[test]
    fn extension_filters_use_saved_page_values_and_the_selected_scope() {
        let root = tempfile::tempdir().unwrap();
        let database = Database::new(root.path().join("library.sqlite3"));
        database.initialize().unwrap();
        let save = |name: &str, site: &str, profile: &str, material: &str, mass: &str| {
            let url = format!("https://example.test/{site}/{name}");
            let attributes = [
                ("catalog_profile", profile),
                ("material", material),
                ("mass", mass),
            ]
            .into_iter()
            .map(|(kind, value)| MetadataAttribute {
                kind: kind.into(),
                label: kind.into(),
                value: value.into(),
                source_url: None,
                is_female: None,
            })
            .collect();
            database
                .upsert_scraped_item(&ScrapedItem {
                    page_url: url.clone(),
                    site_key: site.into(),
                    title: name.into(),
                    raw_html: String::new(),
                    attributes,
                    images: vec![ScrapedImage {
                        source_url: format!("{url}.jpg"),
                        preview_url: None,
                        alt_text: None,
                        width: None,
                        height: None,
                        sort_order: 0,
                        local_file_path: None,
                    }],
                })
                .unwrap()
                .page_id
        };
        let first = save("First", "a", "examples", "Brass", "2,5");
        let second = save("Second", "b", "examples", "Brass", "10");
        save("Bad numeric", "a", "examples", "Brass", "10 unknown");
        save("Other choice", "a", "examples", "Copper", "6");
        save("Other group", "c", "outside", "Aluminum", "7");

        let field = |attribute: &str, kind| SearchField {
            attribute: attribute.into(),
            label: attribute.into(),
            kind,
            unit: None,
        };
        let material = field("material", FieldType::Choice);
        let mass = field("mass", FieldType::NumberRange);
        let options = database
            .extension_filter_options(
                &ExtensionFilterScope::Profile("examples".into()),
                &[material.clone(), mass.clone()],
            )
            .unwrap();
        assert_eq!(options["material"], ["Brass", "Copper"]);
        assert!(!options.contains_key("mass"));
        assert_eq!(
            database
                .extension_filter_options(
                    &ExtensionFilterScope::Site("b".into()),
                    &[material.clone()]
                )
                .unwrap()["material"],
            ["Brass"]
        );
        let mut query = SearchQuery {
            catalog_profile: Some("examples".into()),
            extension_filters: vec![
                ExtensionSearchFilter {
                    field: material,
                    value: ExtensionFilterValue::Choice(" brass ".into()),
                },
                ExtensionSearchFilter {
                    field: mass,
                    value: ExtensionFilterValue::NumberRange {
                        min: "2,5".into(),
                        max: "10".into(),
                    },
                },
            ],
            ..Default::default()
        };
        let found = database.search_images(&query).unwrap();
        let ids: std::collections::BTreeSet<_> =
            found.iter().map(|image| image.page_id()).collect();
        assert_eq!(ids, [first, second].into());
        database
            .reserve_number_backfill(NumberField::for_query(&query))
            .unwrap()
            .run()
            .unwrap();
        let found = database.search_images(&query).unwrap();
        let ids: std::collections::BTreeSet<_> =
            found.iter().map(|image| image.page_id()).collect();
        assert_eq!(ids, [first, second].into());
        query.catalog_profile = None;
        query.site_key = Some("b".into());
        let found = database.search_images(&query).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].page_id(), second);
        assert_eq!(save("Second", "b", "examples", "Brass", "11"), second);
        assert!(database.search_images(&query).unwrap().is_empty());
        query.extension_filters[1].value = ExtensionFilterValue::NumberRange {
            min: "12".into(),
            max: "10".into(),
        };
        assert!(database
            .search_images(&query)
            .unwrap_err()
            .to_string()
            .contains("minimum"));
    }
}
