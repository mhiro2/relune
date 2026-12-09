//! Property tests for SVG and HTML output built from hostile identifiers.
//!
//! Small schemas whose table, column, type, comment, view, and enum names mix
//! markup characters, controls, and arbitrary Unicode are rendered through the
//! full pipeline. The SVG must stay well-formed XML that names every node and
//! edge by its schema ID, and the HTML must embed that SVG unchanged next to
//! metadata that keeps every identifier exactly.

use std::collections::BTreeSet;

use proptest::prelude::*;
use proptest::sample::select;
use relune_app::{GroupingSpec, InputSource, OutputFormat, RenderRequest, render};
use relune_core::{
    Column, ColumnId, ColumnSemantics, Enum, ForeignKey, GroupingStrategy, ReferentialAction,
    Schema, Table, TableId, View, qualified_identifier,
};

/// Markup delimiters, characters XML forbids or normalizes, and multi-byte
/// text, spliced between arbitrary characters.
fn hostile_text() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            select(
                &[
                    "<",
                    ">",
                    "&",
                    "\"",
                    "'",
                    "&amp;",
                    "]]>",
                    "<!--",
                    "-->",
                    "</script>",
                    "</svg>",
                    "\t",
                    "\n",
                    "\r",
                    "\r\n",
                    "\n  ",
                    "\0",
                    "\u{8}",
                    "\u{1f}",
                    "\u{7f}",
                    "\u{85}",
                    "\u{fffe}",
                    "\u{ffff}",
                    "\u{2028}",
                    "\u{202e}",
                    "表",
                    "é",
                    "🦀",
                    ".",
                    " ",
                ][..]
            )
            .prop_map(str::to_string),
            any::<char>().prop_map(String::from),
        ],
        0..6,
    )
    .prop_map(|parts| parts.concat())
}

/// Hostile text behind a fixed prefix, so generated names stay non-empty and
/// distinct even after case folding.
fn name(prefix: String) -> impl Strategy<Value = String> {
    hostile_text().prop_map(move |text| format!("{prefix}{text}"))
}

fn column(table: usize, index: usize) -> impl Strategy<Value = Column> {
    (
        name(format!("c{index}")),
        hostile_text(),
        prop::option::of(hostile_text()),
    )
        .prop_map(move |(name, data_type, comment)| Column {
            id: ColumnId((table * 10 + index) as u64),
            name,
            data_type: format!("t{data_type}"),
            nullable: index > 0,
            is_primary_key: index == 0,
            comment,
            enum_values: None,
            semantics: ColumnSemantics::default(),
        })
}

fn table(index: usize) -> impl Strategy<Value = Table> {
    (
        name(format!("t{index}")),
        prop::option::of(name("s".to_string())),
        prop::option::of(hostile_text()),
        (1..=3usize).prop_flat_map(move |count| {
            (0..count)
                .map(|column_index| column(index, column_index))
                .collect::<Vec<_>>()
        }),
    )
        .prop_map(move |(name, schema_name, comment, columns)| Table {
            id: TableId(index as u64 + 1),
            stable_id: qualified_identifier(schema_name.as_deref(), &name),
            schema_name,
            name,
            columns,
            foreign_keys: Vec::new(),
            indexes: Vec::new(),
            primary_key_name: None,
            comment,
            check_constraints: Vec::new(),
        })
}

fn view() -> impl Strategy<Value = View> {
    (
        name("v".to_string()),
        prop::option::of(name("s".to_string())),
        prop::collection::vec(hostile_text(), 1..=2),
    )
        .prop_map(|(name, schema_name, columns)| View {
            id: qualified_identifier(schema_name.as_deref(), &name),
            schema_name,
            name,
            columns: columns
                .into_iter()
                .enumerate()
                .map(|(index, text)| Column {
                    id: ColumnId(100 + index as u64),
                    name: format!("c{index}{text}"),
                    data_type: "text".to_string(),
                    nullable: true,
                    is_primary_key: false,
                    comment: None,
                    enum_values: None,
                    semantics: ColumnSemantics::default(),
                })
                .collect(),
            definition: None,
        })
}

fn enum_type() -> impl Strategy<Value = Enum> {
    (
        name("e".to_string()),
        prop::collection::vec(hostile_text(), 1..=3),
    )
        .prop_map(|(name, values)| Enum {
            id: name.clone(),
            schema_name: None,
            name,
            values: values
                .into_iter()
                .enumerate()
                .map(|(index, text)| format!("x{index}{text}"))
                .collect(),
        })
}

/// One to three tables, each after the first optionally referencing the
/// first table's key, plus an optional view and enum.
fn schema() -> impl Strategy<Value = Schema> {
    (1..=3usize)
        .prop_flat_map(|count| {
            (
                (0..count).map(table).collect::<Vec<_>>(),
                prop::collection::vec(prop::option::of(prop::option::of(hostile_text())), count),
                prop::option::of(view()),
                prop::option::of(enum_type()),
            )
        })
        .prop_map(|(mut tables, references, view, enum_type)| {
            let target = tables[0].clone();
            for (table, reference) in tables.iter_mut().zip(references).skip(1) {
                let Some(fk_name) = reference else { continue };
                let from = table
                    .columns
                    .last()
                    .expect("table has columns")
                    .name
                    .clone();
                table.foreign_keys.push(ForeignKey {
                    name: fk_name,
                    from_columns: vec![from],
                    to_schema: target.schema_name.clone(),
                    to_table: target.name.clone(),
                    to_columns: vec![target.columns[0].name.clone()],
                    on_delete: ReferentialAction::NoAction,
                    on_update: ReferentialAction::NoAction,
                });
            }
            Schema {
                tables,
                views: view.into_iter().collect(),
                enums: enum_type.into_iter().collect(),
            }
        })
}

/// Node IDs the diagram should carry, in schema order.
fn node_ids(schema: &Schema) -> Vec<String> {
    schema
        .tables
        .iter()
        .map(|table| table.stable_id.clone())
        .chain(schema.views.iter().map(|view| view.id.clone()))
        .chain(schema.enums.iter().map(|enum_type| enum_type.id.clone()))
        .collect()
}

/// Column names each node lists, keyed by node ID: table and view columns,
/// and enum values.
fn node_columns(schema: &Schema) -> Vec<(String, Vec<String>)> {
    let names = |columns: &[Column]| columns.iter().map(|column| column.name.clone()).collect();
    schema
        .tables
        .iter()
        .map(|table| (table.stable_id.clone(), names(&table.columns)))
        .chain(
            schema
                .views
                .iter()
                .map(|view| (view.id.clone(), names(&view.columns))),
        )
        .chain(
            schema
                .enums
                .iter()
                .map(|enum_type| (enum_type.id.clone(), enum_type.values.clone())),
        )
        .collect()
}

/// Foreign-key edges as `(from, to)` node IDs.
fn fk_edges(schema: &Schema) -> BTreeSet<(String, String)> {
    let target = &schema.tables[0].stable_id;
    schema
        .tables
        .iter()
        .filter(|table| !table.foreign_keys.is_empty())
        .map(|table| (table.stable_id.clone(), target.clone()))
        .collect()
}

/// What an XML parser reads back from an escaped attribute: characters XML
/// forbids become U+FFFD and everything else, whitespace included, survives.
///
/// XML 1.0 cannot carry those characters even as references, so an ID that
/// contains one differs from its exact copy in the HTML metadata.
fn parsed_attribute(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
                char::REPLACEMENT_CHARACTER
            }
            ch => ch,
        })
        .collect()
}

fn render_as(schema: &Schema, output_format: OutputFormat) -> Result<String, TestCaseError> {
    let json = serde_json::to_string(&relune_core::export::export_schema(schema))
        .map_err(|error| TestCaseError::fail(error.to_string()))?;
    let result = render(RenderRequest {
        input: InputSource::schema_json(json),
        output_format,
        grouping: GroupingSpec {
            strategy: GroupingStrategy::BySchema,
        },
        ..Default::default()
    })
    .map_err(|error| TestCaseError::fail(format!("render failed: {error}")))?;
    Ok(result.content)
}

/// Checks that `svg` parses and names every node and foreign-key edge by the
/// schema's IDs as an XML parser reads them back.
fn check_svg(svg: &str, schema: &Schema) -> Result<(), TestCaseError> {
    let document = roxmltree::Document::parse(svg)
        .map_err(|error| TestCaseError::fail(format!("{error}\n{svg}")))?;
    let root = document.root_element();
    prop_assert_eq!(root.tag_name().name(), "svg");

    let mut expected_nodes: Vec<String> = node_ids(schema)
        .iter()
        .map(|id| parsed_attribute(id))
        .collect();
    expected_nodes.sort();
    for attribute in ["data-table-id", "data-id"] {
        let mut actual: Vec<&str> = root
            .descendants()
            .filter_map(|node| node.attribute(attribute))
            .collect();
        actual.sort_unstable();
        prop_assert_eq!(&actual, &expected_nodes, "{}", attribute);
    }

    for (id, columns) in node_columns(schema) {
        let id = parsed_attribute(&id);
        let node = root
            .descendants()
            .find(|node| node.attribute("data-table-id") == Some(id.as_str()))
            .ok_or_else(|| TestCaseError::fail(format!("node {id:?} missing")))?;
        let actual: Vec<&str> = node
            .descendants()
            .filter_map(|node| node.attribute("data-column-name"))
            .collect();
        let expected: Vec<String> = columns.iter().map(|name| parsed_attribute(name)).collect();
        prop_assert_eq!(actual, expected, "columns of {:?}", id);
    }

    let expected_edges: BTreeSet<(String, String)> = fk_edges(schema)
        .into_iter()
        .map(|(from, to)| (parsed_attribute(&from), parsed_attribute(&to)))
        .collect();
    let actual_edges: BTreeSet<(String, String)> = root
        .descendants()
        .filter(|node| node.attribute("data-edge-kind").is_some())
        .filter_map(|node| Some((node.attribute("data-from")?, node.attribute("data-to")?)))
        .map(|(from, to)| (from.to_string(), to.to_string()))
        .collect();
    prop_assert_eq!(actual_edges, expected_edges);
    Ok(())
}

/// Returns the text between the first `start` and the next `end` after it.
fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let to = from + text[from..].find(end)?;
    Some(&text[from..to])
}

proptest! {
    // Every case runs the whole parse, layout, and render pipeline, so a few
    // dozen cases keep the suite fast while still mixing every fragment.
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn svg_parses_and_keeps_node_ids(schema in schema()) {
        let svg = render_as(&schema, OutputFormat::Svg)?;
        check_svg(&svg, &schema)?;
    }

    #[test]
    fn html_embeds_parseable_svg_and_exact_metadata(schema in schema()) {
        let html = render_as(&schema, OutputFormat::Html)?;

        let canvas = between(&html, r#"<div class="canvas" id="canvas">"#, "</div>")
            .ok_or_else(|| TestCaseError::fail("canvas not found"))?;
        let svg = &canvas[canvas.find("<svg").ok_or_else(|| TestCaseError::fail("svg not found"))?..];
        check_svg(svg.trim_end(), &schema)?;

        let metadata = between(&html, "data-relune-metadata>", "</script>")
            .ok_or_else(|| TestCaseError::fail("metadata not found"))?;
        let metadata: serde_json::Value = serde_json::from_str(metadata)
            .map_err(|error| TestCaseError::fail(format!("{error}\n{metadata}")))?;

        let mut actual_nodes: Vec<&str> = metadata["tables"]
            .as_array()
            .ok_or_else(|| TestCaseError::fail("metadata has no tables"))?
            .iter()
            .filter_map(|table| table["id"].as_str())
            .collect();
        actual_nodes.sort_unstable();
        let mut expected_nodes = node_ids(&schema);
        expected_nodes.sort();
        prop_assert_eq!(actual_nodes, expected_nodes);

        for table in &schema.tables {
            let entry = metadata["tables"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|entry| entry["id"] == table.stable_id.as_str())
                .ok_or_else(|| TestCaseError::fail(format!("{:?} missing", table.stable_id)))?;
            prop_assert_eq!(entry["table_name"].as_str(), Some(table.name.as_str()));
            let columns: Vec<(&str, &str)> = entry["columns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|column| Some((column["name"].as_str()?, column["data_type"].as_str()?)))
                .collect();
            let expected: Vec<(&str, &str)> = table
                .columns
                .iter()
                .map(|column| (column.name.as_str(), column.data_type.as_str()))
                .collect();
            prop_assert_eq!(columns, expected);
        }

        let actual_edges: BTreeSet<(String, String)> = metadata["edges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|edge| Some((edge["from"].as_str()?.to_string(), edge["to"].as_str()?.to_string())))
            .collect();
        prop_assert_eq!(actual_edges, fk_edges(&schema));
    }
}
