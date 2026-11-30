//! Wall-clock benchmark for schema analysis on large schemas.
//!
//! Times validation, lint, diff, and review rules, all of which resolve
//! every foreign key to its target table. Run with `make bench` (or
//! `cargo bench -p relune-core`). Sizes and the number of timed runs can be
//! overridden with `RELUNE_BENCH_TABLES` (comma-separated) and
//! `RELUNE_BENCH_RUNS`.

use std::hint::black_box;
use std::time::{Duration, Instant};

use relune_core::{
    Column, ColumnId, ColumnSemantics, EffectiveDialect, ForeignKey, ReferentialAction,
    ReviewRuleId, Schema, Table, TableId, diff_schemas, lint_schema, run_rules,
};

const DEFAULT_TABLES: [usize; 3] = [2000, 5000, 10000];
const DEFAULT_RUNS: usize = 3;
const SCHEMAS: [&str; 4] = ["public", "billing", "auth", "analytics"];

fn env_list(name: &str) -> Option<Vec<usize>> {
    let value = std::env::var(name).ok()?;
    value
        .split(',')
        .map(|part| part.trim().parse().ok())
        .collect()
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn column(id: usize, name: String, data_type: &str, nullable: bool) -> Column {
    Column {
        id: ColumnId(u64::try_from(id).expect("column id fits in u64")),
        is_primary_key: name == "id",
        name,
        data_type: data_type.to_string(),
        nullable,
        comment: None,
        enum_values: None,
        semantics: ColumnSemantics::default(),
    }
}

/// Builds `table_count` tables spread over a few schemas. Every table but the
/// first few references its module's first table and a global hub; half of
/// the references leave the schema unqualified so they resolve through the
/// referencing table's schema. `revision` changes a few columns and drops a
/// few references, so two revisions diff like a real migration.
fn synthetic_schema(table_count: usize, revision: usize) -> Schema {
    let schema_of = |index: usize| SCHEMAS[index / 64 % SCHEMAS.len()];
    let tables = (0..table_count)
        .map(|index| {
            let changed = revision > 0 && index % 7 == 0;
            let mut columns = vec![
                column(1, "id".to_string(), "bigint", false),
                column(2, "name".to_string(), "text", !changed),
                column(
                    3,
                    "amount".to_string(),
                    if changed { "integer" } else { "bigint" },
                    true,
                ),
            ];
            let mut foreign_keys = Vec::new();
            let module_start = index - index % 16;
            for (slot, target) in [module_start, index % 4].into_iter().enumerate() {
                if index < 4 || target == index || (changed && slot == 1) {
                    continue;
                }
                let from = format!("ref_{slot}_id");
                columns.push(column(columns.len() + 1, from.clone(), "bigint", true));
                foreign_keys.push(ForeignKey {
                    name: Some(format!("fk_t{index:05}_{slot}")),
                    from_columns: vec![from],
                    to_schema: (index % 2 == 0).then(|| schema_of(target).to_string()),
                    to_table: format!("t{target:05}"),
                    to_columns: vec!["id".to_string()],
                    on_delete: ReferentialAction::NoAction,
                    on_update: ReferentialAction::NoAction,
                });
            }
            Table {
                id: TableId(u64::try_from(index + 1).expect("table id fits in u64")),
                stable_id: format!("{}.t{index:05}", schema_of(index)),
                schema_name: Some(schema_of(index).to_string()),
                name: format!("t{index:05}"),
                columns,
                foreign_keys,
                indexes: vec![],
                primary_key_name: None,
                check_constraints: Vec::new(),
                comment: None,
            }
        })
        .collect();
    Schema {
        tables,
        views: vec![],
        enums: vec![],
    }
}

fn time<T>(runs: usize, mut f: impl FnMut() -> T) -> Duration {
    let samples = (0..runs)
        .map(|_| {
            let start = Instant::now();
            black_box(f());
            start.elapsed()
        })
        .collect();
    median(samples)
}

fn main() {
    let sizes = env_list("RELUNE_BENCH_TABLES").unwrap_or_else(|| DEFAULT_TABLES.to_vec());
    let runs = env_list("RELUNE_BENCH_RUNS")
        .and_then(|runs| runs.first().copied())
        .unwrap_or(DEFAULT_RUNS)
        .max(1);

    println!(
        "{:>7} {:>11} {:>11} {:>11} {:>11}",
        "tables", "validate", "lint", "diff", "review"
    );
    for &tables in &sizes {
        let before = synthetic_schema(tables, 0);
        let after = synthetic_schema(tables, 1);
        let diff = diff_schemas(&before, &after);
        let validate = time(runs, || black_box(&before).validate());
        let lint = time(runs, || lint_schema(black_box(&before)));
        let diff_time = time(runs, || diff_schemas(black_box(&before), black_box(&after)));
        let review = time(runs, || {
            run_rules(
                black_box(&diff),
                &before,
                &after,
                ReviewRuleId::all_rules(),
                EffectiveDialect::Postgres,
            )
        });
        println!(
            "{tables:>7} {:>9.1}ms {:>9.1}ms {:>9.1}ms {:>9.1}ms",
            validate.as_secs_f64() * 1000.0,
            lint.as_secs_f64() * 1000.0,
            diff_time.as_secs_f64() * 1000.0,
            review.as_secs_f64() * 1000.0,
        );
    }
}
