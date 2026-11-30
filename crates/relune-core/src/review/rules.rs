//! Review rule implementations.
//!
//! Each rule consumes the `SchemaDiff` plus the `before` and `after`
//! schemas and emits zero or more `RiskFinding`s. Rules are intentionally
//! pure: suppression, configuration, and ordering happen in the caller.

use std::collections::{HashMap, HashSet};

use super::{DialectScope, EffectiveDialect, ReviewRuleId, ReviewSeverity, RiskFinding};
use crate::SqlDialect;
use crate::diff::{
    ChangeKind, ColumnDiff, ForeignKeyDiff, IndexDiff, SchemaDiff, TableDiff, normalize_sql_case,
};
use crate::model::{
    Column, Enum, ForeignKey, ForeignKeyTargetResolution, ReferentialAction, Schema, Table,
    TableLookup,
};

/// Runs every rule in `applied_rules` against the diff.
///
/// `dialect` is the effective dialect resolved by the caller (CLI, wasm,
/// or a direct library user). It gates the lock-risk rules that only
/// fire on a specific dialect via `ReviewRuleId::dialect_scope`; other
/// rules ignore it. The caller is responsible for filtering out
/// suppressed rules and suppressing per-table afterwards; this function
/// only enforces "did the user select this rule" and "does the dialect
/// scope match".
//
// The dispatcher hits 12 rule arms; splitting it would only force the
// shared `selected` / `context` state through helper signatures.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn run_rules(
    diff: &SchemaDiff,
    before: &Schema,
    after: &Schema,
    applied_rules: &[ReviewRuleId],
    dialect: EffectiveDialect,
) -> Vec<RiskFinding> {
    let context = RuleContext::build(diff, before, after, dialect);
    let mut findings = Vec::new();
    let selected: HashSet<ReviewRuleId> = applied_rules.iter().copied().collect();

    for table_diff in &diff.modified_tables {
        let Some(after_table) = context.after_table(&table_diff.stable_id) else {
            continue;
        };
        let before_table = context.before_table(&table_diff.stable_id);

        for column_diff in &table_diff.column_diffs {
            if context.rule_active(ReviewRuleId::DropColumn, &selected) {
                check_drop_column(column_diff, after_table, &mut findings);
            }
            if context.rule_active(ReviewRuleId::DropEnumValue, &selected) {
                check_drop_inline_enum_value(column_diff, after_table, &mut findings);
            }
            if context.rule_active(ReviewRuleId::DropColumnReferenced, &selected) {
                check_drop_column_referenced(
                    table_diff,
                    column_diff,
                    before_table,
                    &context,
                    &mut findings,
                );
            }
            if context.rule_active(ReviewRuleId::AddNotNullOnExisting, &selected) {
                check_add_not_null_on_existing(
                    table_diff,
                    column_diff,
                    before_table,
                    after_table,
                    &mut findings,
                );
            }
            if context.rule_active(ReviewRuleId::TypeNarrow, &selected) {
                check_type_narrow(table_diff, column_diff, after_table, &mut findings);
            }
            if context.rule_active(ReviewRuleId::DropPkOrUnique, &selected) {
                check_drop_pk_or_unique_column(
                    table_diff,
                    column_diff,
                    before_table,
                    after_table,
                    &context,
                    &mut findings,
                );
            }
            if context.rule_active(ReviewRuleId::AlterColumnType, &selected) {
                check_alter_column_type_lock(
                    table_diff,
                    column_diff,
                    after_table,
                    &context,
                    &mut findings,
                );
            }
        }

        for index_diff in &table_diff.index_diffs {
            if context.rule_active(ReviewRuleId::DropPkOrUnique, &selected) {
                check_drop_pk_or_unique_index(
                    table_diff,
                    index_diff,
                    before_table,
                    after_table,
                    &context,
                    &mut findings,
                );
            }
            if context.rule_active(ReviewRuleId::AddUniqueOnExisting, &selected) {
                check_add_unique_on_existing(
                    table_diff,
                    index_diff,
                    before_table,
                    after_table,
                    &mut findings,
                );
            }
            if context.rule_active(ReviewRuleId::AddIndexOnLargeTable, &selected) {
                check_add_index_on_large_table(
                    table_diff,
                    index_diff,
                    after_table,
                    &context,
                    &mut findings,
                );
            }
        }

        if context.rule_active(ReviewRuleId::AddUniqueOnExisting, &selected) {
            check_add_pk_on_existing(table_diff, before_table, after_table, &mut findings);
        }
        if context.rule_active(ReviewRuleId::AddCheckOnExisting, &selected) {
            check_add_check_on_existing(table_diff, before_table, after_table, &mut findings);
        }

        if context.rule_active(ReviewRuleId::DropPkOrUnique, &selected) {
            check_drop_pk_or_unique_widened(
                table_diff,
                before_table,
                after_table,
                &context,
                &mut findings,
            );
        }

        for fk_diff in &table_diff.fk_diffs {
            if context.rule_active(ReviewRuleId::AddCascadeDelete, &selected) {
                check_add_cascade_delete(table_diff, fk_diff, after_table, &context, &mut findings);
            }
            if context.rule_active(ReviewRuleId::FkWithoutIndex, &selected) {
                check_fk_without_index(table_diff, fk_diff, after_table, &mut findings);
            }
            if context.rule_active(ReviewRuleId::AddFkOnExisting, &selected) {
                check_add_fk_on_existing(table_diff, fk_diff, after_table, &context, &mut findings);
            }
        }

        if context.rule_active(ReviewRuleId::RewriteTable, &selected) {
            check_rewrite_table(
                table_diff,
                before_table,
                after_table,
                &context,
                &mut findings,
            );
        }
    }

    if context.rule_active(ReviewRuleId::DropTable, &selected) {
        check_drop_table(diff, &context, &mut findings);
    }
    if context.rule_active(ReviewRuleId::DropEnumValue, &selected) {
        check_drop_named_enum_value(diff, &context, &mut findings);
    }
    if context.rule_active(ReviewRuleId::DropTableReferenced, &selected) {
        check_drop_table_referenced(diff, &context, &mut findings);
    }

    findings
}

struct RuleContext<'a> {
    before: &'a Schema,
    after: &'a Schema,
    /// Table-reference resolution for `before`.
    before_tables: TableLookup<'a>,
    /// Table-reference resolution for `after`.
    after_tables: TableLookup<'a>,
    /// Lower-cased `schema.table` (or bare `table`) → table in `before`.
    /// Only used to resolve `SchemaDiff::removed_tables`, which carries
    /// display names.
    before_by_qname: HashMap<String, &'a Table>,
    /// `stable_id` → table in `before`. The diff pairs tables by this id,
    /// so it finds the `before` side even when a table was renamed.
    before_by_id: HashMap<&'a str, &'a Table>,
    /// `stable_id` → table in `after`.
    after_by_id: HashMap<&'a str, &'a Table>,
    /// FKs in `before` grouped by the `stable_id` of the table they
    /// reference, resolved once instead of per rule and per change.
    incoming: HashMap<&'a str, Vec<IncomingFk<'a>>>,
    /// Set of FK names + (table, columns) that are removed by this diff.
    /// Used to decide whether a referenced column / table is being
    /// "intentionally" disconnected at the same time.
    removed_fks: HashSet<RemovedFk>,
    /// `stable_id`s of the tables removed by this diff.
    removed_tables: HashSet<&'a str>,
    /// Effective dialect used to gate lock-risk rules.
    dialect: EffectiveDialect,
}

/// An FK in `before` together with the table that owns it.
struct IncomingFk<'a> {
    owner: &'a Table,
    fk: &'a ForeignKey,
    /// Whether this diff removes the FK (directly, by changing its shape,
    /// or by dropping its owner table).
    removed: bool,
}

/// Groups the FKs in `before` by the `stable_id` of the table they reference.
fn index_incoming_fks<'a>(
    before: &'a Schema,
    before_tables: &TableLookup<'a>,
    removed_fks: &HashSet<RemovedFk>,
) -> HashMap<&'a str, Vec<IncomingFk<'a>>> {
    let mut incoming: HashMap<&'a str, Vec<IncomingFk<'a>>> = HashMap::new();
    for owner in &before.tables {
        for fk in &owner.foreign_keys {
            if let ForeignKeyTargetResolution::Found(target) = before_tables.resolve(
                owner.schema_name.as_deref(),
                fk.to_schema.as_deref(),
                &fk.to_table,
            ) {
                incoming
                    .entry(target.stable_id.as_str())
                    .or_default()
                    .push(IncomingFk {
                        owner,
                        fk,
                        removed: removed_fks.contains(&RemovedFk::of_fk(owner, fk)),
                    });
            }
        }
    }
    incoming
}

/// Build a lower-cased `qualified_name` → `&Table` lookup for one side of
/// the diff. Schemas may legally contain multiple tables that lower-case
/// to the same key (e.g. `Users` and `users` under `PostgreSQL`'s
/// case-folding); the first occurrence wins to mirror the prior linear
/// `find` semantics.
fn index_tables_by_qname(schema: &Schema) -> HashMap<String, &Table> {
    let mut map = HashMap::with_capacity(schema.tables.len());
    for table in &schema.tables {
        map.entry(table.qualified_name().to_ascii_lowercase())
            .or_insert(table);
    }
    map
}

/// Build a `stable_id` → `&Table` lookup; the first occurrence wins.
fn index_tables_by_id(schema: &Schema) -> HashMap<&str, &Table> {
    let mut map = HashMap::with_capacity(schema.tables.len());
    for table in &schema.tables {
        map.entry(table.stable_id.as_str()).or_insert(table);
    }
    map
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RemovedFk {
    /// `stable_id` of the table that owns the FK.
    table_id: String,
    /// Optional FK constraint name (lower-cased).
    fk_name: Option<String>,
    /// Lower-cased ordered tuple of `(from_column, to_column)` pairs.
    column_pairs: Vec<(String, String)>,
    /// Lower-cased target schema, normalized to the owner schema when
    /// the FK was unqualified. Lets two homonym targets (e.g.
    /// `auth.users` and `public.users`) be tracked separately.
    to_schema: Option<String>,
    /// Lower-cased target table bare name.
    to_table: String,
}

impl RemovedFk {
    fn new(
        owner_id: &str,
        owner_schema: Option<&str>,
        fk_name: Option<&str>,
        from_columns: &[String],
        to_columns: &[String],
        to_schema: Option<&str>,
        to_table: &str,
    ) -> Self {
        Self {
            table_id: owner_id.to_string(),
            fk_name: fk_name.map(str::to_lowercase),
            column_pairs: from_columns
                .iter()
                .zip(to_columns)
                .map(|(f, t)| (f.to_lowercase(), t.to_lowercase()))
                .collect(),
            to_schema: to_schema.or(owner_schema).map(str::to_ascii_lowercase),
            to_table: to_table.to_lowercase(),
        }
    }

    fn of_fk(owner: &Table, fk: &ForeignKey) -> Self {
        Self::new(
            &owner.stable_id,
            owner.schema_name.as_deref(),
            fk.name.as_deref(),
            &fk.from_columns,
            &fk.to_columns,
            fk.to_schema.as_deref(),
            &fk.to_table,
        )
    }
}

impl<'a> RuleContext<'a> {
    fn build(
        diff: &SchemaDiff,
        before: &'a Schema,
        after: &'a Schema,
        dialect: EffectiveDialect,
    ) -> Self {
        let before_tables = TableLookup::new(before);
        let after_tables = TableLookup::new(after);
        let before_by_qname = index_tables_by_qname(before);
        let before_by_id = index_tables_by_id(before);
        let after_by_id = index_tables_by_id(after);

        let mut removed_fks: HashSet<RemovedFk> = HashSet::new();
        for table_diff in &diff.modified_tables {
            let id = table_diff.stable_id.as_str();
            let before_owner = before_by_id.get(id).copied();
            let after_owner = after_by_id.get(id).copied();
            // Owner schema lets us treat `REFERENCES users` and
            // `REFERENCES <owner_schema>.users` as the same shape.
            let owner_schema = before_owner
                .or(after_owner)
                .and_then(|t| t.schema_name.as_deref());
            for fk_diff in &table_diff.fk_diffs {
                // The "old shape" of an FK is gone in `after` only when its
                // column pairs or target table actually moved. A `Modified`
                // diff that only flips `ON DELETE` / `ON UPDATE` keeps the
                // same reference, so we must NOT add it to `removed_fks` —
                // doing so would silence drop-column-referenced and friends
                // even though the FK still depends on the dropped column.
                let removed_shape = match fk_diff.change_kind {
                    ChangeKind::Removed => fk_diff.old_value.as_ref(),
                    ChangeKind::Modified => {
                        match (fk_diff.old_value.as_ref(), fk_diff.new_value.as_ref()) {
                            (Some(old), Some(new))
                                if fk_shape_changed(
                                    old,
                                    new,
                                    owner_schema,
                                    &before_tables,
                                    &after_tables,
                                ) =>
                            {
                                Some(old)
                            }
                            _ => None,
                        }
                    }
                    ChangeKind::Added => None,
                };
                if let Some(old) = removed_shape {
                    // If the after side still has an FK on the same owner
                    // table that resolves to the same target and column
                    // pairs, the reference survives (e.g. an FK rename
                    // shows up as Removed + Added). Skip — otherwise
                    // cross-table rules would be silenced for the
                    // surviving reference.
                    if fk_shape_survives_in_after(
                        old,
                        before_owner,
                        after_owner,
                        owner_schema,
                        &before_tables,
                        &after_tables,
                    ) {
                        continue;
                    }
                    removed_fks.insert(RemovedFk::new(
                        id,
                        owner_schema,
                        old.name.as_deref(),
                        &old.from_columns,
                        &old.to_columns,
                        old.to_schema.as_deref(),
                        &old.to_table,
                    ));
                }
            }
        }
        // FKs that vanish because their owning table is removed should
        // also be considered "removed" for cross-table accounting.
        let removed_tables: HashSet<&'a str> = diff
            .removed_tables
            .iter()
            .filter_map(|name| before_by_qname.get(&name.to_ascii_lowercase()))
            .map(|table| table.stable_id.as_str())
            .collect();
        for table in &before.tables {
            if removed_tables.contains(table.stable_id.as_str()) {
                for fk in &table.foreign_keys {
                    removed_fks.insert(RemovedFk::of_fk(table, fk));
                }
            }
        }

        let incoming = index_incoming_fks(before, &before_tables, &removed_fks);

        Self {
            before,
            after,
            before_tables,
            after_tables,
            before_by_qname,
            before_by_id,
            after_by_id,
            incoming,
            removed_fks,
            removed_tables,
            dialect,
        }
    }

    /// Returns true when a rule is selected by the caller and its
    /// `dialect_scope` includes the effective dialect.
    ///
    /// Lock-risk rules with `DialectScope::OneOf(...)` silently skip
    /// when the dialect is `Auto` or outside the rule's scope; the
    /// caller does not need to pre-filter `applied_rules`.
    fn rule_active(&self, rule: ReviewRuleId, selected: &HashSet<ReviewRuleId>) -> bool {
        if !selected.contains(&rule) {
            return false;
        }
        match rule.dialect_scope() {
            DialectScope::Any => true,
            DialectScope::OneOf(scopes) => match self.dialect {
                EffectiveDialect::Auto => false,
                EffectiveDialect::Postgres => scopes.contains(&SqlDialect::Postgres),
                EffectiveDialect::Mysql => scopes.contains(&SqlDialect::Mysql),
                EffectiveDialect::Sqlite => scopes.contains(&SqlDialect::Sqlite),
            },
        }
    }

    fn before_table(&self, stable_id: &str) -> Option<&'a Table> {
        self.before_by_id.get(stable_id).copied()
    }

    fn after_table(&self, stable_id: &str) -> Option<&'a Table> {
        self.after_by_id.get(stable_id).copied()
    }

    /// Finds a removed table in `before` by the display name that
    /// `SchemaDiff::removed_tables` carries.
    fn removed_table(&self, qualified_name: &str) -> Option<&'a Table> {
        self.before_by_qname
            .get(&qualified_name.to_ascii_lowercase())
            .copied()
    }

    fn is_removed_table(&self, table: &Table) -> bool {
        self.removed_tables.contains(table.stable_id.as_str())
    }

    /// FKs in `before` that reference `target`, including self-references.
    fn incoming_fks(&self, target: &Table) -> &[IncomingFk<'a>] {
        self.incoming
            .get(target.stable_id.as_str())
            .map_or(&[], Vec::as_slice)
    }

    /// Returns true if the FK on `owner` is removed in this diff (either
    /// directly or because the owning table was dropped).
    fn fk_is_removed(&self, owner: &Table, fk: &ForeignKey) -> bool {
        self.removed_fks.contains(&RemovedFk::of_fk(owner, fk))
    }
}

/// Returns true when at least one FK with `removed`'s shape survives
/// in `after` *over and above* what already existed in `before`. In
/// other words, `after_count(shape) >= before_count(shape)`. Used to
/// suppress `RemovedFk` registration when a FK is just renamed or
/// dropped-and-recreated with the same shape — without
/// over-suppressing when `before` had multiple same-shape FKs and only
/// some of them are dropped (in which case `after_count < before_count`
/// and the dropped FK is a genuine loss).
fn fk_shape_survives_in_after(
    removed: &crate::export::ForeignKeyExport,
    before_owner: Option<&Table>,
    after_owner: Option<&Table>,
    owner_schema: Option<&str>,
    before: &TableLookup<'_>,
    after: &TableLookup<'_>,
) -> bool {
    let Some(after_owner) = after_owner else {
        return false;
    };
    let removed_target = resolve_table_id(
        before,
        removed.to_schema.as_deref(),
        &removed.to_table,
        owner_schema,
    );
    let removed_pairs: Vec<(String, String)> = removed
        .from_columns
        .iter()
        .zip(removed.to_columns.iter())
        .map(|(f, t)| (f.to_ascii_lowercase(), t.to_ascii_lowercase()))
        .collect();
    let shape_matches = |fk: &ForeignKey, tables: &TableLookup<'_>, target: &Option<String>| {
        let candidate_target =
            resolve_table_id(tables, fk.to_schema.as_deref(), &fk.to_table, owner_schema);
        let target_eq = match (target, &candidate_target) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => {
                let normalize = |s: Option<&str>| s.or(owner_schema).map(str::to_ascii_lowercase);
                normalize(removed.to_schema.as_deref()) == normalize(fk.to_schema.as_deref())
                    && removed.to_table.eq_ignore_ascii_case(&fk.to_table)
            }
            _ => false,
        };
        if !target_eq {
            return false;
        }
        if fk.from_columns.len() != removed_pairs.len() {
            return false;
        }
        fk.from_columns
            .iter()
            .zip(fk.to_columns.iter())
            .zip(removed_pairs.iter())
            .all(|((f, t), (rf, rt))| f.eq_ignore_ascii_case(rf) && t.eq_ignore_ascii_case(rt))
    };
    let before_count = before_owner.map_or(0, |t| {
        t.foreign_keys
            .iter()
            .filter(|fk| shape_matches(fk, before, &removed_target))
            .count()
    });
    let after_count = after_owner
        .foreign_keys
        .iter()
        .filter(|fk| shape_matches(fk, after, &removed_target))
        .count();
    after_count >= before_count
}

/// Returns true when an FK's reference shape (target table + column
/// pairs) differs between `old` and `new`. Used to distinguish a true
/// retarget (old shape is gone in `after`) from a referential-action
/// only change (`ON DELETE` / `ON UPDATE`) that preserves the
/// reference.
///
/// Comparison goes through [`resolve_table_id`] using the same
/// owner-schema-preferred + bare-name fallback policy as the incoming-FK
/// index, so an unqualified `REFERENCES users`
/// that resolves to `auth.users` via fallback is treated as the same
/// shape when the FK is later spelled `REFERENCES auth.users`. The
/// `before` / `after` schemas are used to resolve the old/new sides
/// respectively, since a same-name homonym may have appeared between
/// states.
fn fk_shape_changed(
    old: &crate::export::ForeignKeyExport,
    new: &crate::export::ForeignKeyExport,
    owner_schema: Option<&str>,
    before: &TableLookup<'_>,
    after: &TableLookup<'_>,
) -> bool {
    let old_target = resolve_table_id(
        before,
        old.to_schema.as_deref(),
        &old.to_table,
        owner_schema,
    );
    let new_target = resolve_table_id(after, new.to_schema.as_deref(), &new.to_table, owner_schema);
    let target_eq = match (&old_target, &new_target) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => {
            // Neither side resolves to a known table — fall back to the
            // raw `(schema, table)` pair, normalizing `None` against the
            // owner schema.
            let resolve_raw = |s: Option<&str>| s.or(owner_schema).map(str::to_ascii_lowercase);
            resolve_raw(old.to_schema.as_deref()) == resolve_raw(new.to_schema.as_deref())
                && old.to_table.eq_ignore_ascii_case(&new.to_table)
        }
        _ => false,
    };
    let columns_eq = old.from_columns.len() == new.from_columns.len()
        && old.to_columns.len() == new.to_columns.len()
        && old
            .from_columns
            .iter()
            .zip(new.from_columns.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        && old
            .to_columns
            .iter()
            .zip(new.to_columns.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b));
    !(target_eq && columns_eq)
}

fn fk_label(fk: &ForeignKey, owner_qname: &str) -> String {
    fk.name.clone().unwrap_or_else(|| {
        format!(
            "{}({})->{}({})",
            owner_qname,
            fk.from_columns.join(","),
            fk.to_table,
            fk.to_columns.join(",")
        )
    })
}

fn fk_label_short(fk: &ForeignKey) -> String {
    fk.name
        .clone()
        .unwrap_or_else(|| format!("{}({})", fk.to_table, fk.from_columns.join(",")))
}

/// `risk/drop-column` — column dropped from an existing table. The
/// stored values are gone once the migration runs, regardless of
/// whether anything references the column. Generated columns are
/// skipped because their values are derived from other columns.
fn check_drop_column(
    column_diff: &ColumnDiff,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    if column_diff.change_kind != ChangeKind::Removed {
        return;
    }
    if column_diff
        .old_value
        .as_ref()
        .is_some_and(|column| column.semantics.generated.is_some())
    {
        return;
    }
    let qname = after_table.qualified_name();
    findings.push(
        RiskFinding::new(
            ReviewRuleId::DropColumn,
            ReviewSeverity::Breaking,
            format!(
                "Column {}.{} is dropped. Its stored data will be permanently lost.",
                qname, column_diff.column_name,
            ),
        )
        .with_table(&after_table.stable_id, &qname)
        .with_column(&column_diff.column_name)
        .with_mitigation(
            "Back up or migrate the data first, and ship application code that no longer reads the column before dropping it.",
        ),
    );
}

/// `risk/drop-table` — existing table dropped. Every row is lost,
/// independent of whether any FK references the table.
fn check_drop_table(diff: &SchemaDiff, context: &RuleContext<'_>, findings: &mut Vec<RiskFinding>) {
    for removed in &diff.removed_tables {
        let Some(removed_table) = context.removed_table(removed) else {
            continue;
        };
        let removed_qname = removed_table.qualified_name();
        findings.push(
            RiskFinding::new(
                ReviewRuleId::DropTable,
                ReviewSeverity::Breaking,
                format!("Table {removed_qname} is dropped. All of its rows will be permanently lost."),
            )
            .with_table(&removed_table.stable_id, &removed_qname)
            .with_mitigation(
                "Back up or migrate the data first, and ship application code that no longer reads the table before dropping it.",
            ),
        );
    }
}

const DROP_ENUM_VALUE_MITIGATION: &str = "Rewrite rows holding the removed value(s) to a surviving value before removing them from the enum.";

fn quoted_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| format!("'{value}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `risk/drop-enum-value` for inline enums (`MySQL` `ENUM(...)` /
/// `SET(...)`): a value present before is missing after. A column that
/// stops being an enum altogether keeps its data as text and is left to
/// the type-change rules.
fn check_drop_inline_enum_value(
    column_diff: &ColumnDiff,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    if column_diff.change_kind != ChangeKind::Modified {
        return;
    }
    let (Some(old_values), Some(new_values)) = (
        column_diff
            .old_value
            .as_ref()
            .and_then(|c| c.enum_values.as_ref()),
        column_diff
            .new_value
            .as_ref()
            .and_then(|c| c.enum_values.as_ref()),
    ) else {
        return;
    };
    let removed: Vec<&str> = old_values
        .iter()
        .filter(|value| !new_values.contains(value))
        .map(String::as_str)
        .collect();
    if removed.is_empty() {
        return;
    }
    let qname = after_table.qualified_name();
    findings.push(
        RiskFinding::new(
            ReviewRuleId::DropEnumValue,
            ReviewSeverity::Breaking,
            format!(
                "Column {}.{} drops enum value(s) {}. Existing rows holding them will fail the migration or lose their value.",
                qname,
                column_diff.column_name,
                quoted_list(&removed),
            ),
        )
        .with_table(&after_table.stable_id, &qname)
        .with_column(&column_diff.column_name)
        .with_mitigation(DROP_ENUM_VALUE_MITIGATION),
    );
}

/// `risk/drop-enum-value` for named enum types: one finding per
/// pre-existing column that still uses the enum after the migration.
/// An enum no existing column uses holds no data, so removing its
/// values is not reported.
fn check_drop_named_enum_value(
    diff: &SchemaDiff,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    for enum_diff in &diff.modified_enums {
        let mut removed: Vec<(usize, &str)> = enum_diff
            .value_diffs
            .iter()
            .filter(|value| value.change_kind == ChangeKind::Removed)
            .map(|value| {
                (
                    value.old_position.unwrap_or(usize::MAX),
                    value.value.as_str(),
                )
            })
            .collect();
        if removed.is_empty() {
            continue;
        }
        removed.sort_unstable();
        let removed: Vec<&str> = removed.into_iter().map(|(_, value)| value).collect();
        let Some(enum_type) = context.after.enums.iter().find(|e| {
            e.qualified_name()
                .eq_ignore_ascii_case(&enum_diff.enum_name)
        }) else {
            continue;
        };
        let Some(before_enum) = context
            .before
            .enums
            .iter()
            .find(|e| same_enum_identity(e, enum_type))
        else {
            continue;
        };
        let enum_qname = enum_type.qualified_name();

        for after_table in &context.after.tables {
            let Some(before_table) = context.before_table(&after_table.stable_id) else {
                continue;
            };
            for column in &after_table.columns {
                // Only columns that held this enum before the migration
                // carry rows with the removed values.
                let held_enum = before_table.columns.iter().any(|c| {
                    c.name.eq_ignore_ascii_case(&column.name)
                        && column_uses_enum(c, before_table, before_enum)
                });
                if !held_enum || !column_uses_enum(column, after_table, enum_type) {
                    continue;
                }
                let qname = after_table.qualified_name();
                findings.push(
                    RiskFinding::new(
                        ReviewRuleId::DropEnumValue,
                        ReviewSeverity::Breaking,
                        format!(
                            "Enum {} drops value(s) {} used by column {}.{}. Existing rows holding them will fail the migration or lose their value.",
                            enum_qname,
                            quoted_list(&removed),
                            qname,
                            column.name,
                        ),
                    )
                    .with_table(&after_table.stable_id, &qname)
                    .with_column(&column.name)
                    .with_mitigation(DROP_ENUM_VALUE_MITIGATION),
                );
            }
        }
    }
}

/// Mirrors the case-insensitive `(schema, name)` identity the diff uses
/// to pair enums across the two schemas.
fn same_enum_identity(a: &Enum, b: &Enum) -> bool {
    a.name.eq_ignore_ascii_case(&b.name)
        && match (a.schema_name.as_deref(), b.schema_name.as_deref()) {
            (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
            (None, None) => true,
            _ => false,
        }
}

/// Splits a column type such as `auth."OrderStatus"[]` into its
/// unquoted name parts (`["auth", "OrderStatus"]`), dropping array
/// suffixes (`[]`, `[][]`, `[5]`). Returns `None` for unbalanced quotes.
fn type_name_parts(data_type: &str) -> Option<Vec<String>> {
    let mut data_type = data_type.trim();
    while let Some(element) = data_type
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once('['))
        .map(|(element, _)| element.trim_end())
    {
        data_type = element;
    }
    let mut parts = vec![String::new()];
    let mut chars = data_type.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                parts.last_mut()?.push('"');
            }
            '"' => quoted = !quoted,
            '.' if !quoted => parts.push(String::new()),
            _ => parts.last_mut()?.push(ch),
        }
    }
    (!quoted).then_some(parts)
}

/// Returns true when `column`'s type names `enum_type` (optionally as
/// an array, with or without quoted identifiers). A bare type name
/// matches an enum in the table's schema, or any enum when either side
/// is unqualified.
fn column_uses_enum(column: &Column, table: &Table, enum_type: &Enum) -> bool {
    let Some(parts) = type_name_parts(&column.data_type) else {
        return false;
    };
    let (type_schema, type_name) = match parts.as_slice() {
        [name] => (None, name),
        [schema, name] => (Some(schema.as_str()), name),
        _ => return false,
    };
    if !type_name.eq_ignore_ascii_case(&enum_type.name) {
        return false;
    }
    let scope = type_schema.or(table.schema_name.as_deref());
    match (enum_type.schema_name.as_deref(), scope) {
        (Some(enum_schema), Some(scope)) => enum_schema.eq_ignore_ascii_case(scope),
        _ => true,
    }
}

/// `risk/drop-column-referenced` — column being dropped is still
/// referenced by some FK.
fn check_drop_column_referenced(
    table_diff: &TableDiff,
    column_diff: &ColumnDiff,
    before_table: Option<&Table>,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    if column_diff.change_kind != ChangeKind::Removed {
        return;
    }
    let Some(before_table) = before_table else {
        return;
    };

    let before_qname = before_table.qualified_name();

    // Outgoing FKs: the dropped column appears in `from_columns`.
    for fk in &before_table.foreign_keys {
        if !fk
            .from_columns
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&column_diff.column_name))
        {
            continue;
        }
        if context.fk_is_removed(before_table, fk) {
            continue;
        }
        let related = resolve_table_id(
            &context.before_tables,
            fk.to_schema.as_deref(),
            &fk.to_table,
            before_table.schema_name.as_deref(),
        );
        let mut finding = RiskFinding::new(
            ReviewRuleId::DropColumnReferenced,
            ReviewSeverity::Breaking,
            format!(
                "Column {}.{} is referenced by FK {}. Dropping it will fail.",
                before_qname,
                column_diff.column_name,
                fk_label(fk, &before_qname),
            ),
        )
        .with_table(&before_table.stable_id, &before_qname)
        .with_column(&column_diff.column_name)
        .with_mitigation("Drop or update the referencing FK in the same migration.");
        if let Some(name) = &fk.name {
            finding = finding.with_fk_name(name);
        }
        if let Some(related_id) = related {
            finding = finding.with_related_table(related_id);
        }
        findings.push(finding);
    }

    // Incoming FKs across the schema (including self-references on the
    // same table): something references the dropped column as a FK target.
    for incoming in context.incoming_fks(before_table) {
        let (other_table, fk) = (incoming.owner, incoming.fk);
        if incoming.removed
            || !fk
                .to_columns
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&column_diff.column_name))
        {
            continue;
        }
        // For same-table FKs, the outgoing-FK loop above already emits a
        // finding when the dropped column is in `from_columns`. Avoid
        // double-reporting that case here.
        if other_table.stable_id == before_table.stable_id
            && fk
                .from_columns
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&column_diff.column_name))
        {
            continue;
        }
        let other_qname = other_table.qualified_name();
        let mut finding = RiskFinding::new(
            ReviewRuleId::DropColumnReferenced,
            ReviewSeverity::Breaking,
            format!(
                "Column {}.{} is referenced by FK {} on {}. Dropping it will fail.",
                before_qname,
                column_diff.column_name,
                fk_label_short(fk),
                other_qname,
            ),
        )
        .with_table(&before_table.stable_id, &before_qname)
        .with_column(&column_diff.column_name)
        .with_related_table(&other_table.stable_id)
        .with_mitigation("Drop or update the referencing FK in the same migration.");
        if let Some(name) = &fk.name {
            finding = finding.with_fk_name(name);
        }
        findings.push(finding);
    }
    let _ = table_diff;
}

/// `risk/drop-table-referenced` — table being dropped is still
/// referenced by some FK that survives the migration.
fn check_drop_table_referenced(
    diff: &SchemaDiff,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    for removed in &diff.removed_tables {
        let Some(removed_table) = context.removed_table(removed) else {
            continue;
        };
        let removed_qname = removed_table.qualified_name();

        for incoming in context.incoming_fks(removed_table) {
            let (other_table, fk) = (incoming.owner, incoming.fk);
            // Self-references and FKs whose owner is dropped as well go away
            // together with the table.
            if incoming.removed
                || other_table.stable_id == removed_table.stable_id
                || context.is_removed_table(other_table)
            {
                continue;
            }
            let other_qname = other_table.qualified_name();
            let mut finding = RiskFinding::new(
                ReviewRuleId::DropTableReferenced,
                ReviewSeverity::Breaking,
                format!(
                    "Table {} is referenced by FK {} on {}. Dropping it will fail.",
                    removed_qname,
                    fk_label_short(fk),
                    other_qname,
                ),
            )
            .with_table(&removed_table.stable_id, &removed_qname)
            .with_related_table(&other_table.stable_id)
            .with_mitigation("Drop or repoint the referencing FKs in the same migration.");
            if let Some(name) = &fk.name {
                finding = finding.with_fk_name(name);
            }
            findings.push(finding);
        }
    }
}

/// `risk/add-not-null-on-existing` — NOT NULL added to a column on an
/// existing table.
fn check_add_not_null_on_existing(
    table_diff: &TableDiff,
    column_diff: &ColumnDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    // Skip new tables entirely (handled by SchemaDiff.added_tables).
    if before_table.is_none() {
        return;
    }

    let triggered = match column_diff.change_kind {
        // A value the database fills in for existing rows (DEFAULT,
        // identity, generated, auto-increment) satisfies the constraint.
        ChangeKind::Added => column_diff
            .new_value
            .as_ref()
            .is_some_and(|v| !v.nullable && !fills_existing_rows(v)),
        // Existing NULLs still fail `SET NOT NULL`, whatever the default.
        ChangeKind::Modified => {
            let was_nullable = column_diff.old_value.as_ref().is_some_and(|v| v.nullable);
            let is_now_not_nullable = column_diff.new_value.as_ref().is_some_and(|v| !v.nullable);
            was_nullable && is_now_not_nullable
        }
        ChangeKind::Removed => false,
    };
    if !triggered {
        return;
    }

    findings.push(
        RiskFinding::new(
            ReviewRuleId::AddNotNullOnExisting,
            ReviewSeverity::Warning,
            format!(
                "NOT NULL column {}.{} was added to an existing table. Existing rows may fail the constraint.",
                table_diff.table_name, column_diff.column_name,
            ),
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_column(&column_diff.column_name)
        .with_mitigation("Add as nullable, backfill, then ALTER to NOT NULL."),
    );
}

/// Returns true when adding `column` gives every existing row a non-NULL
/// value: a non-NULL `DEFAULT`, an identity or generated definition, or an
/// auto-increment / `SERIAL` type.
fn fills_existing_rows(column: &crate::export::ColumnExport) -> bool {
    let semantics = &column.semantics;
    let has_default = semantics.default_expression.as_deref().is_some_and(|expr| {
        // `DEFAULT NULL` (optionally cast, e.g. `NULL::text`) fills nothing.
        let value = expr.split("::").next().unwrap_or(expr).trim();
        let value = value.trim_start_matches('(').trim_end_matches(')').trim();
        !value.eq_ignore_ascii_case("null")
    });
    has_default
        || semantics.generated.is_some()
        || generates_distinct_values(&column.data_type, semantics)
}

/// Returns true when the database numbers a column's rows itself (identity,
/// auto-increment, or a `SERIAL` type), so every row gets a distinct value.
fn generates_distinct_values(data_type: &str, semantics: &crate::model::ColumnSemantics) -> bool {
    semantics.identity.is_some()
        || semantics.auto_increment
        || matches!(
            data_type.trim().to_ascii_lowercase().as_str(),
            "serial" | "bigserial" | "smallserial" | "serial2" | "serial4" | "serial8"
        )
}

/// `risk/type-narrow` — column data type is being narrowed in a way
/// that may reject existing data.
fn check_type_narrow(
    table_diff: &TableDiff,
    column_diff: &ColumnDiff,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    if column_diff.change_kind != ChangeKind::Modified {
        return;
    }
    let (Some(old), Some(new)) = (
        column_diff.old_value.as_ref(),
        column_diff.new_value.as_ref(),
    ) else {
        return;
    };
    let Some((old_label, new_label)) = detect_type_narrowing(&old.data_type, &new.data_type) else {
        return;
    };

    findings.push(
        RiskFinding::new(
            ReviewRuleId::TypeNarrow,
            ReviewSeverity::Breaking,
            format!(
                "Column {}.{} is being narrowed from {} to {}. Existing data may be truncated or rejected.",
                table_diff.table_name, column_diff.column_name, old_label, new_label,
            ),
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_column(&column_diff.column_name)
        .with_mitigation("Verify all existing values fit the new type before applying."),
    );
}

/// Detect a narrowing transition between two data type strings. Returns
/// the canonicalized old/new labels for use in the finding message.
fn detect_type_narrowing(old: &str, new: &str) -> Option<(String, String)> {
    let old_norm = old.trim().to_ascii_uppercase();
    let new_norm = new.trim().to_ascii_uppercase();
    if old_norm == new_norm {
        return None;
    }

    // Character/string types. Adding a fixed upper bound where there was
    // none (TEXT/CLOB or unbounded VARCHAR -> VARCHAR(n)) or shrinking an
    // existing bound can both reject or truncate existing data. The bound is
    // compared dialect-independently so that the lengths are what matter, not
    // the CHAR/VARCHAR spelling.
    if let (Some((old_kind, old_bound)), Some((new_kind, new_bound))) =
        (parse_string_type(&old_norm), parse_string_type(&new_norm))
    {
        match (old_bound, new_bound) {
            (None, Some(new_n)) => {
                return Some((old_norm.clone(), format!("{new_kind}({new_n})")));
            }
            (Some(old_n), Some(new_n)) if new_n < old_n => {
                return Some((
                    format!("{old_kind}({old_n})"),
                    format!("{new_kind}({new_n})"),
                ));
            }
            _ => {}
        }
    }

    // NUMERIC(P, S) holds `P - S` integer digits and `S` fractional digits;
    // losing either rejects or rounds existing values, as in
    // NUMERIC(10,2) -> NUMERIC(10,4) (12345678.00 no longer fits).
    if let (Some((old_p, old_s)), Some((new_p, new_s))) =
        (parse_numeric(&old_norm), parse_numeric(&new_norm))
        && (i64::from(new_p) - i64::from(new_s) < i64::from(old_p) - i64::from(old_s)
            || new_s < old_s)
    {
        return Some((
            format!("NUMERIC({old_p},{old_s})"),
            format!("NUMERIC({new_p},{new_s})"),
        ));
    }

    // Integer range shrink: a signed type cannot become unsigned without
    // losing negatives, and the new type needs as many magnitude bits.
    if let (Some(old_int), Some(new_int)) = (parse_int(&old_norm), parse_int(&new_norm))
        && ((new_int.unsigned && !old_int.unsigned)
            || new_int.magnitude_bits() < old_int.magnitude_bits())
    {
        return Some((old_norm, new_norm));
    }

    None
}

/// Classify a character/string type, returning its canonical kind label and
/// declared length bound. A `None` bound means the type carries no fixed
/// upper bound we can compare against — a TEXT/CLOB type or a bare VARCHAR.
/// `value` must already be trimmed and upper-cased.
///
/// The sized `MySQL` text variants (`TINYTEXT`/`MEDIUMTEXT`/`LONGTEXT`) are
/// intentionally not recognised: comparing them correctly needs per-type max
/// lengths, and folding them into "unbounded" would mis-flag a widening such
/// as `TINYTEXT -> VARCHAR(1000)` as a narrowing.
fn parse_string_type(value: &str) -> Option<(&'static str, Option<u32>)> {
    // Unbounded text types: no length we can compare against.
    if matches!(value, "TEXT" | "CLOB") {
        return Some(("TEXT", None));
    }
    // CHARACTER must be matched before CHAR, and CHARACTER VARYING before
    // both, so the longer keyword wins.
    let (kind, rest) = if let Some(rest) = value.strip_prefix("CHARACTER VARYING") {
        ("VARCHAR", rest)
    } else if let Some(rest) = value.strip_prefix("VARCHAR") {
        ("VARCHAR", rest)
    } else if let Some(rest) = value.strip_prefix("CHARACTER") {
        ("CHAR", rest)
    } else if let Some(rest) = value.strip_prefix("CHAR") {
        ("CHAR", rest)
    } else {
        return None;
    };
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        // Bare VARCHAR / CHARACTER VARYING is unbounded, but bare CHAR /
        // CHARACTER is CHAR(1) in standard SQL.
        let bound = if kind == "CHAR" { Some(1) } else { None };
        return Some((kind, bound));
    }
    let inner = trimmed.strip_prefix('(')?.strip_suffix(')')?;
    let n = inner.trim().parse::<u32>().ok()?;
    Some((kind, Some(n)))
}

/// Parse `NUMERIC(P, S)` / `DECIMAL(P, S)` into precision and scale. A
/// missing scale is 0 in standard SQL, `PostgreSQL`, and `MySQL`. A bare
/// `NUMERIC` is not parsed: it is unbounded in `PostgreSQL` but
/// `DECIMAL(10,0)` in `MySQL`.
fn parse_numeric(value: &str) -> Option<(u32, u32)> {
    let rest = value
        .strip_prefix("NUMERIC")
        .or_else(|| value.strip_prefix("DECIMAL"))?
        .trim();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    let (p, s) = inner.split_once(',').unwrap_or((inner, "0"));
    Some((p.trim().parse().ok()?, s.trim().parse().ok()?))
}

/// An integer type's storage width and signedness.
#[derive(Debug, Clone, Copy)]
struct IntType {
    bits: u32,
    unsigned: bool,
}

impl IntType {
    /// Bits available for the absolute value of a non-negative value.
    const fn magnitude_bits(self) -> u32 {
        if self.unsigned {
            self.bits
        } else {
            self.bits - 1
        }
    }
}

fn parse_int(value: &str) -> Option<IntType> {
    // Drop the MySQL display width so that e.g. `BIGINT(20) UNSIGNED` reads as
    // `BIGINT UNSIGNED`. `value` is already upper-cased, and ZEROFILL implies
    // UNSIGNED in MySQL.
    let mut words = value.split_whitespace();
    let base = words.next()?.split('(').next()?;
    let bits = match base {
        "BIGINT" | "INT8" => 64,
        "INT" | "INTEGER" | "INT4" => 32,
        "MEDIUMINT" => 24,
        "SMALLINT" | "INT2" => 16,
        "TINYINT" => 8,
        _ => return None,
    };
    let unsigned = words.any(|word| matches!(word, "UNSIGNED" | "ZEROFILL"));
    Some(IntType { bits, unsigned })
}

/// `risk/drop-pk-or-unique` (column path) — primary key column going
/// away by either column drop or losing its `is_primary_key` flag.
fn check_drop_pk_or_unique_column(
    table_diff: &TableDiff,
    column_diff: &ColumnDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    let Some(before_table) = before_table else {
        return;
    };

    let was_pk = column_diff
        .old_value
        .as_ref()
        .is_some_and(|v| v.primary_key);
    let is_pk_now = column_diff
        .new_value
        .as_ref()
        .is_some_and(|v| v.primary_key);
    let lost_pk = match column_diff.change_kind {
        ChangeKind::Removed => was_pk,
        ChangeKind::Modified => was_pk && !is_pk_now,
        ChangeKind::Added => false,
    };
    if !lost_pk {
        return;
    }

    let before_pk_cols: Vec<String> = before_table
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    let after_pk_cols: Vec<String> = after_table
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    if same_column_set(&after_pk_cols, &before_pk_cols) {
        return;
    }
    if already_unique_in(after_table, &before_pk_cols) {
        return;
    }

    let (severity, related_fk) = evaluate_key_loss_severity(before_table, &before_pk_cols, context);

    let message = match (severity, &related_fk) {
        (ReviewSeverity::Breaking, Some((other_qname, fk_label))) => format!(
            "Primary key on {} ({}) is being dropped while FK {} on {} still references it. Migration will fail.",
            table_diff.table_name,
            before_pk_cols.join(","),
            fk_label,
            other_qname,
        ),
        _ => format!(
            "Primary key on {} ({}) is being dropped without replacement. Application logic relying on it may break.",
            table_diff.table_name,
            before_pk_cols.join(","),
        ),
    };

    let mitigation = match severity {
        ReviewSeverity::Breaking => "Drop or repoint the referencing FKs in the same migration.",
        _ => "Add a replacement PRIMARY KEY in the same migration if uniqueness is still required.",
    };

    let mut finding = RiskFinding::new(ReviewRuleId::DropPkOrUnique, severity, message)
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_columns(primary_key_names(before_table))
        .with_column(&column_diff.column_name)
        .with_mitigation(mitigation);
    if let Some((_, fk_text)) = related_fk {
        finding = finding.with_fk_name(fk_text);
    }
    findings.push(finding);
}

/// `risk/drop-pk-or-unique` (index path) — UNIQUE index dropped or
/// losing its uniqueness invariant.
/// `true` when an exported index enforces full uniqueness over its plain
/// columns: it is unique, non-partial, and every key part is a plain column
/// with no prefix length. A partial, expression, or prefix (e.g. `email(10)`)
/// UNIQUE does not guarantee whole-column uniqueness and so cannot back a
/// foreign key.
fn index_export_is_full_unique(export: &crate::export::IndexExport) -> bool {
    export.unique
        && export.predicate.is_none()
        && export.key_parts.iter().all(|part| match part {
            crate::model::IndexKey::Column(column) => column.prefix_length.is_none(),
            crate::model::IndexKey::Expression(_) => false,
        })
}

/// Column names an index constrains by their *raw whole value*: plain columns
/// with no prefix length, in key order, excluding expression and prefix
/// (`email(10)`) parts. Uniqueness guaranteed elsewhere over these columns
/// carries over to this index, whereas prefix/expression uniqueness is over a
/// transformed value and cannot be substituted for (or by) whole-column
/// uniqueness.
fn index_export_raw_plain_columns(export: &crate::export::IndexExport) -> Vec<String> {
    export
        .key_parts
        .iter()
        .filter_map(|part| match part {
            crate::model::IndexKey::Column(column) if column.prefix_length.is_none() => {
                Some(column.name.clone())
            }
            _ => None,
        })
        .collect()
}

fn check_drop_pk_or_unique_index(
    table_diff: &TableDiff,
    index_diff: &IndexDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    let lost_unique = match index_diff.change_kind {
        ChangeKind::Removed => index_diff.old_value.as_ref().is_some_and(|v| v.unique),
        ChangeKind::Modified => {
            // If the old index was a full UNIQUE, any modification can weaken the
            // guarantee over its exact column set — losing the flag, degrading to
            // partial/expression/prefix, or widening the column set (e.g.
            // `UNIQUE(code)` -> `UNIQUE(code, tenant_id)` drops the `code`-alone
            // guarantee). The `already_unique_in(after, old_columns)` check below
            // suppresses it when `after` still guarantees uniqueness over the old
            // columns. A non-full UNIQUE only counts when it loses the flag.
            if index_diff
                .old_value
                .as_ref()
                .is_some_and(index_export_is_full_unique)
            {
                true
            } else {
                let was_unique = index_diff.old_value.as_ref().is_some_and(|v| v.unique);
                let is_unique_now = index_diff.new_value.as_ref().is_some_and(|v| v.unique);
                was_unique && !is_unique_now
            }
        }
        ChangeKind::Added => false,
    };
    if !lost_unique {
        return;
    }
    let Some(old) = index_diff.old_value.as_ref() else {
        return;
    };
    let old_columns = old.column_names();
    let lower_cols: Vec<String> = old_columns.iter().map(|c| c.to_ascii_lowercase()).collect();
    // A remaining index only replaces the dropped uniqueness when the dropped
    // index constrained raw whole columns; a full/PK unique in `after` over the
    // same columns does not replace a dropped prefix/expression uniqueness (it
    // constrains a different, transformed value), so judge the replacement on
    // the dropped index's raw prefix-free plain columns.
    if already_unique_in(after_table, &index_export_raw_plain_columns(old)) {
        return;
    }

    // Only a full UNIQUE (no predicate, every key part a full plain column)
    // guarantees uniqueness over the flattened column set, so only then may a
    // referencing FK escalate the loss to `Breaking`. A partial, expression, or
    // prefix UNIQUE flattens to a column set it does not actually enforce, which
    // would wrongly promote an FK that references those columns.
    let is_full_unique = index_export_is_full_unique(old);
    let (severity, related_fk) = if is_full_unique {
        before_table.map_or((ReviewSeverity::Warning, None), |bt| {
            evaluate_key_loss_severity(bt, &lower_cols, context)
        })
    } else {
        (ReviewSeverity::Warning, None)
    };

    let label = old
        .name
        .clone()
        .unwrap_or_else(|| format!("({})", old_columns.join(",")));
    let message = match (severity, &related_fk) {
        (ReviewSeverity::Breaking, Some((other_qname, fk_label))) => format!(
            "UNIQUE index {}.{} is being dropped while FK {} on {} still references the column set ({}). Migration may fail.",
            table_diff.table_name,
            label,
            fk_label,
            other_qname,
            old_columns.join(","),
        ),
        _ => format!(
            "UNIQUE index {}.{} is being dropped without replacement. Application logic relying on uniqueness may break.",
            table_diff.table_name, label,
        ),
    };
    let mitigation = match severity {
        ReviewSeverity::Breaking => "Drop or repoint the referencing FKs in the same migration.",
        _ => "Add a replacement UNIQUE in the same migration if uniqueness is still required.",
    };
    let mut finding = RiskFinding::new(ReviewRuleId::DropPkOrUnique, severity, message)
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_columns(old_columns.iter().map(ToString::to_string))
        .with_constraint_name_opt(old.name.as_deref())
        .with_mitigation(mitigation);
    if let Some((_, fk_text)) = related_fk {
        finding = finding.with_fk_name(fk_text);
    }
    findings.push(finding);
}

/// `risk/drop-pk-or-unique` (PK widening path) — every original PK column
/// remains a PK column in `after`, but the PK has been widened with extra
/// columns. The original column set is no longer guaranteed unique, so an
/// FK that still references just the original set will not resolve.
///
/// The column-path check only fires when a column loses its PK status;
/// it cannot see this case because no column actually drops out.
fn check_drop_pk_or_unique_widened(
    table_diff: &TableDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    let Some(before_table) = before_table else {
        return;
    };

    let before_pk_cols: Vec<String> = before_table
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    if before_pk_cols.is_empty() {
        return;
    }
    let after_pk_cols: Vec<String> = after_table
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.to_ascii_lowercase())
        .collect();

    if same_column_set(&after_pk_cols, &before_pk_cols) {
        return;
    }
    // Only the strict-superset case is unique to this check; if any
    // before-PK column is missing from after, the column-path check
    // already fires for it.
    if !covers(&after_pk_cols, &before_pk_cols) {
        return;
    }
    if already_unique_in(after_table, &before_pk_cols) {
        return;
    }

    let (severity, related_fk) = evaluate_key_loss_severity(before_table, &before_pk_cols, context);

    let message = match (severity, &related_fk) {
        (ReviewSeverity::Breaking, Some((other_qname, fk_label))) => format!(
            "Primary key on {} is being widened from ({}) to ({}). FK {} on {} still references ({}), which is no longer guaranteed unique. Migration will fail.",
            table_diff.table_name,
            before_pk_cols.join(","),
            after_pk_cols.join(","),
            fk_label,
            other_qname,
            before_pk_cols.join(","),
        ),
        _ => format!(
            "Primary key on {} is being widened from ({}) to ({}). The original column set is no longer guaranteed unique.",
            table_diff.table_name,
            before_pk_cols.join(","),
            after_pk_cols.join(","),
        ),
    };

    let mitigation = match severity {
        ReviewSeverity::Breaking => {
            "Add a UNIQUE index on the original PK columns or repoint the referencing FKs in the same migration."
        }
        _ => {
            "Add a UNIQUE index on the original PK columns if the uniqueness guarantee is still required."
        }
    };

    let mut finding = RiskFinding::new(ReviewRuleId::DropPkOrUnique, severity, message)
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_columns(primary_key_names(before_table))
        .with_mitigation(mitigation);
    if let Some((_, fk_text)) = related_fk {
        finding = finding.with_fk_name(fk_text);
    }
    findings.push(finding);
}

/// Severity of losing the primary key or UNIQUE guarantee over `key_cols`
/// on `before_table`: `Breaking` plus the first surviving FK that
/// references exactly that column set, or `Warning` when none does. A
/// self-referencing FK (e.g. `parent_id -> id`) counts like any other.
fn evaluate_key_loss_severity(
    before_table: &Table,
    key_cols: &[String],
    context: &RuleContext<'_>,
) -> (ReviewSeverity, Option<(String, String)>) {
    if key_cols.is_empty() {
        return (ReviewSeverity::Warning, None);
    }
    let mut sorted_key = key_cols.to_vec();
    sorted_key.sort();

    for incoming in context.incoming_fks(before_table) {
        let (other_table, fk) = (incoming.owner, incoming.fk);
        if incoming.removed || context.is_removed_table(other_table) {
            continue;
        }
        let mut sorted_to: Vec<String> = fk
            .to_columns
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        sorted_to.sort();
        if sorted_to == sorted_key {
            return (
                ReviewSeverity::Breaking,
                Some((other_table.qualified_name(), fk_label_short(fk))),
            );
        }
    }
    (ReviewSeverity::Warning, None)
}

/// `risk/add-unique-on-existing` — UNIQUE index added to an existing table,
/// or an existing index modified so that its uniqueness becomes stricter
/// (gaining the UNIQUE flag, narrowing its key, or dropping a predicate).
fn check_add_unique_on_existing(
    table_diff: &TableDiff,
    index_diff: &IndexDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    let Some(new) = index_diff.new_value.as_ref() else {
        return;
    };
    if !new.unique {
        return;
    }
    match index_diff.change_kind {
        ChangeKind::Added => {}
        ChangeKind::Modified => {
            // An old UNIQUE whose key parts all survive in the new key under
            // the same predicate already implies the new constraint (e.g. a
            // widened key or a method-only change), so no row can newly fail.
            if index_diff
                .old_value
                .as_ref()
                .is_some_and(|old| unique_implies(old, new))
            {
                return;
            }
        }
        ChangeKind::Removed => return,
    }
    let new_columns = new.column_names();
    // Suppress when uniqueness over the new index's raw whole-column key is
    // already guaranteed in `before`: e.g. replacing PRIMARY KEY(id) with
    // UNIQUE(id), adding UNIQUE(id, tenant_id) atop PRIMARY KEY(id), or a
    // partial UNIQUE(email) WHERE ... atop UNIQUE(email). Existing uniqueness
    // over a subset of those raw columns means no existing row can fail.
    //
    // Only the prefix-free plain columns count: a prefix (`email(10)`) or
    // expression (`lower(email)`) key constrains a transformed value that
    // whole-column uniqueness does not guarantee, so those parts are excluded
    // (and a purely prefix/expression UNIQUE is therefore never suppressed).
    if let Some(before) = before_table
        && already_unique_in(before, &index_export_raw_plain_columns(new))
    {
        return;
    }

    let label = new
        .name
        .clone()
        .unwrap_or_else(|| format!("({})", new_columns.join(",")));
    findings.push(
        RiskFinding::new(
            ReviewRuleId::AddUniqueOnExisting,
            ReviewSeverity::Warning,
            if index_diff.change_kind == ChangeKind::Modified {
                format!(
                    "Index {} on ({}) on existing table {} is being changed to a uniqueness constraint the old definition does not guarantee. Existing duplicate rows may fail the constraint.",
                    label,
                    new_columns.join(","),
                    table_diff.table_name,
                )
            } else {
                format!(
                    "UNIQUE index {} on ({}) is being added to existing table {}. Existing duplicate rows will fail the constraint.",
                    label,
                    new_columns.join(","),
                    table_diff.table_name,
                )
            },
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_columns(new_columns.iter().cloned())
        .with_constraint_name_opt(new.name.as_deref())
        .with_mitigation("Verify no duplicates exist or deduplicate before applying."),
    );
}

/// `risk/add-unique-on-existing` (primary key path) — the primary key of
/// an existing table moves onto columns that already hold data and were
/// not guaranteed unique before, e.g. `ADD PRIMARY KEY (email)` or a PK
/// rotated from `id` to `email`. Existing duplicate rows fail it.
///
/// Columns added in the same migration give every existing row the same
/// value, so they add no uniqueness and only the pre-existing PK columns
/// are judged. A new column the database numbers itself (identity,
/// auto-increment, `SERIAL`) makes every key distinct, so the PK is skipped;
/// so is a PK made only of new columns, whose rows are the migration's own.
fn check_add_pk_on_existing(
    table_diff: &TableDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    let Some(before_table) = before_table else {
        return;
    };
    let pk_columns = |table: &Table| -> Vec<String> {
        table
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.to_ascii_lowercase())
            .collect()
    };
    let after_pk_cols = pk_columns(after_table);
    if after_pk_cols.is_empty() || same_column_set(&after_pk_cols, &pk_columns(before_table)) {
        return;
    }
    let existed_before = |name: &String| {
        before_table
            .columns
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(name))
    };
    let numbered_new_column = after_table.columns.iter().any(|c| {
        c.is_primary_key
            && !existed_before(&c.name.to_ascii_lowercase())
            && generates_distinct_values(&c.data_type, &c.semantics)
    });
    let pre_existing: Vec<String> = after_pk_cols
        .iter()
        .filter(|name| existed_before(name))
        .cloned()
        .collect();
    if numbered_new_column
        || pre_existing.is_empty()
        || already_unique_in(before_table, &pre_existing)
    {
        return;
    }

    let columns = after_pk_cols.join(",");
    let finding = RiskFinding::new(
        ReviewRuleId::AddUniqueOnExisting,
        ReviewSeverity::Warning,
        format!(
            "Primary key on ({columns}) is being added to existing table {}. Existing duplicate rows will fail the constraint.",
            table_diff.table_name,
        ),
    )
    .with_table(&after_table.stable_id, &table_diff.table_name)
    .with_columns(primary_key_names(after_table))
    .with_constraint_name_opt(after_table.primary_key_name.as_deref())
    .with_mitigation("Verify no duplicates exist or deduplicate before applying.");
    findings.push(finding);
}

/// `risk/add-check-on-existing` — a table-level `CHECK` is added or its
/// expression changes, or an existing column gains a column-level
/// `CHECK`, on a table that already holds rows. Existing rows that
/// violate the new condition fail the migration. Columns added in the
/// same migration are skipped: their existing rows start out NULL (or at
/// the declared default), which the author controls.
fn check_add_check_on_existing(
    table_diff: &TableDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    if before_table.is_none() {
        return;
    }
    let mitigation = "Verify existing rows satisfy the condition first; on PostgreSQL add the constraint NOT VALID and VALIDATE CONSTRAINT in a separate step.";
    let finding = |expression: &str, name: Option<&str>| {
        let label = name.map_or_else(
            || format!("CHECK ({expression})"),
            |name| format!("CHECK {name} ({expression})"),
        );
        RiskFinding::new(
            ReviewRuleId::AddCheckOnExisting,
            ReviewSeverity::Warning,
            format!(
                "{label} is being added to existing table {}. Existing rows that violate it will fail the migration.",
                table_diff.table_name,
            ),
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_constraint_name_opt(name)
        .with_mitigation(mitigation)
    };

    for check_diff in &table_diff.check_diffs {
        if check_diff.change_kind == ChangeKind::Removed {
            continue;
        }
        if let Some(expression) = &check_diff.new_value {
            findings.push(finding(expression, check_diff.name.as_deref()));
        }
    }

    for column_diff in &table_diff.column_diffs {
        if column_diff.change_kind != ChangeKind::Modified {
            continue;
        }
        let (Some(old), Some(new)) = (&column_diff.old_value, &column_diff.new_value) else {
            continue;
        };
        let old_checks: HashSet<String> = old
            .semantics
            .check_constraints
            .iter()
            .map(|check| normalize_sql_case(&check.expression))
            .collect();
        for check in &new.semantics.check_constraints {
            if !old_checks.contains(&normalize_sql_case(&check.expression)) {
                findings.push(
                    finding(&check.expression, check.name.as_deref())
                        .with_column(&column_diff.column_name),
                );
            }
        }
    }
}

/// Returns true when UNIQUE index `old` guarantees everything UNIQUE index
/// `new` requires: same predicate, and every key part of `old` also appears
/// in `new` (uniqueness on a subset implies uniqueness on a superset).
fn unique_implies(old: &crate::export::IndexExport, new: &crate::export::IndexExport) -> bool {
    fn part_identity(part: &crate::model::IndexKey) -> (bool, String, Option<u32>) {
        match part {
            crate::model::IndexKey::Column(column) => {
                (true, column.name.to_lowercase(), column.prefix_length)
            }
            crate::model::IndexKey::Expression(expr) => (false, normalize_sql_case(expr), None),
        }
    }

    if !old.unique || old.key_parts.is_empty() {
        return false;
    }
    // Compare predicates the way the diff does: keyword case is ignored, but
    // string literals such as `'A'` and `'a'` stay distinct.
    if old.predicate.as_deref().map(normalize_sql_case)
        != new.predicate.as_deref().map(normalize_sql_case)
    {
        return false;
    }
    let new_parts: HashSet<_> = new.key_parts.iter().map(part_identity).collect();
    old.key_parts
        .iter()
        .all(|part| new_parts.contains(&part_identity(part)))
}

/// Returns true when `columns` are already guaranteed unique in `table`
/// — i.e. there exists a primary key or unique index whose column set
/// is a subset of `columns`. Subset suffices because uniqueness on
/// `(a)` implies uniqueness on `(a, b)`.
fn already_unique_in(table: &Table, columns: &[String]) -> bool {
    if columns.is_empty() {
        return false;
    }
    let new_cols: HashSet<String> = columns.iter().map(|c| c.to_ascii_lowercase()).collect();

    let pk_cols: Vec<String> = table
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    if !pk_cols.is_empty() && pk_cols.iter().all(|c| new_cols.contains(c)) {
        return true;
    }

    table.indexes.iter().any(|idx| {
        // A partial unique index only enforces uniqueness over the rows
        // matching its predicate, so it cannot guarantee full uniqueness.
        if !idx.is_unique || idx.predicate.is_some() {
            return false;
        }
        // An expression or prefix (e.g. `email(10)`) key part does not
        // guarantee whole-column uniqueness, so only full plain-column indexes
        // qualify.
        let Some(cols) = idx.full_plain_columns() else {
            return false;
        };
        !cols.is_empty()
            && cols
                .iter()
                .all(|c| new_cols.contains(&c.to_ascii_lowercase()))
    })
}

/// `risk/add-cascade-delete` — FK gains `ON DELETE CASCADE`.
fn check_add_cascade_delete(
    table_diff: &TableDiff,
    fk_diff: &ForeignKeyDiff,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    let triggered = match fk_diff.change_kind {
        ChangeKind::Added => fk_diff
            .new_value
            .as_ref()
            .is_some_and(|v| v.on_delete == ReferentialAction::Cascade),
        ChangeKind::Modified => {
            let is_cascade = |v: Option<&crate::export::ForeignKeyExport>| {
                v.is_some_and(|v| v.on_delete == ReferentialAction::Cascade)
            };
            !is_cascade(fk_diff.old_value.as_ref()) && is_cascade(fk_diff.new_value.as_ref())
        }
        ChangeKind::Removed => false,
    };
    if !triggered {
        return;
    }
    let Some(new) = fk_diff.new_value.as_ref() else {
        return;
    };

    let related_table_id = resolve_table_id(
        &context.after_tables,
        new.to_schema.as_deref(),
        &new.to_table,
        after_table.schema_name.as_deref(),
    );
    let label = new
        .name
        .clone()
        .unwrap_or_else(|| format!("{}({})", new.to_table, new.from_columns.join(",")));
    let mut finding = RiskFinding::new(
        ReviewRuleId::AddCascadeDelete,
        ReviewSeverity::Warning,
        format!(
            "FK {} on {} now uses ON DELETE CASCADE. Deleting {} rows will cascade.",
            label, table_diff.table_name, new.to_table,
        ),
    )
    .with_table(&after_table.stable_id, &table_diff.table_name)
    .with_columns(new.from_columns.iter().cloned())
    .with_mitigation("Confirm the cascade scope is intended; consider RESTRICT/SET NULL if not.");
    if let Some(name) = &new.name {
        finding = finding.with_fk_name(name);
    }
    if let Some(id) = related_table_id {
        finding = finding.with_related_table(id);
    }
    findings.push(finding);
}

/// `risk/fk-without-index` — newly added FK, or an FK moved onto other
/// referencing columns, lacks a supporting index.
fn check_fk_without_index(
    table_diff: &TableDiff,
    fk_diff: &ForeignKeyDiff,
    after_table: &Table,
    findings: &mut Vec<RiskFinding>,
) {
    let Some(new) = fk_diff.new_value.as_ref() else {
        return;
    };
    let qualifies = match fk_diff.change_kind {
        ChangeKind::Added => true,
        ChangeKind::Modified => fk_diff
            .old_value
            .as_ref()
            .is_some_and(|old| !same_ordered_columns(&old.from_columns, &new.from_columns)),
        ChangeKind::Removed => false,
    };
    if !qualifies || fk_columns_are_indexed(after_table, &new.from_columns) {
        return;
    }

    let label = new
        .name
        .clone()
        .unwrap_or_else(|| format!("({})", new.from_columns.join(",")));
    let mut finding = RiskFinding::new(
        ReviewRuleId::FkWithoutIndex,
        ReviewSeverity::Info,
        format!(
            "{} FK {} on {} ({}) has no supporting index.",
            change_label(fk_diff.change_kind),
            label,
            table_diff.table_name,
            new.from_columns.join(","),
        ),
    )
    .with_table(&after_table.stable_id, &table_diff.table_name)
    .with_mitigation(format!(
        "Add an index on ({}) to avoid full-table scans on JOIN.",
        new.from_columns.join(","),
    ));
    if let Some(name) = &new.name {
        finding = finding.with_fk_name(name);
    }
    findings.push(finding.with_columns(new.from_columns.iter().cloned()));
}

/// `risk/add-index-on-large-table` — index added on an existing table,
/// or an existing index changed (which drops and re-creates it);
/// non-CONCURRENT / non-INPLACE builds block writes for the duration of
/// the rebuild.
fn check_add_index_on_large_table(
    table_diff: &TableDiff,
    index_diff: &IndexDiff,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    if index_diff.change_kind == ChangeKind::Removed {
        return;
    }
    // Skip newly added tables: an empty table cannot incur a problematic
    // long lock during index build.
    if context.before_table(&table_diff.stable_id).is_none() {
        return;
    }
    let Some(new) = index_diff.new_value.as_ref() else {
        return;
    };

    let new_columns = new.column_names();
    let label = new
        .name
        .clone()
        .unwrap_or_else(|| format!("({})", new_columns.join(",")));
    let dialect = dialect_word(context.dialect);
    let change = change_label(index_diff.change_kind);
    let (message, mitigation) = match context.dialect {
        EffectiveDialect::Postgres => (
            format!(
                "{change} index {label} on existing table {} ({}) ({dialect}). A non-CONCURRENT CREATE INDEX takes a SHARE lock that blocks writes for the duration of the build.",
                table_diff.table_name,
                new_columns.join(","),
            ),
            "Use CREATE INDEX CONCURRENTLY (and DROP INDEX CONCURRENTLY for rollback) in postgres.",
        ),
        EffectiveDialect::Mysql => (
            format!(
                "{change} index {label} on existing table {} ({}) ({dialect}). Default ALGORITHM=INPLACE may still block writes during rebuild on large tables.",
                table_diff.table_name,
                new_columns.join(","),
            ),
            "Use ALGORITHM=INPLACE, LOCK=NONE explicitly (5.6+) and verify the column type supports it.",
        ),
        // Dispatcher gates lock-risk rules by dialect; these branches are unreachable in practice.
        EffectiveDialect::Auto | EffectiveDialect::Sqlite => return,
    };

    let finding = RiskFinding::new(
        ReviewRuleId::AddIndexOnLargeTable,
        ReviewSeverity::Caution,
        message,
    )
    .with_table(&after_table.stable_id, &table_diff.table_name)
    .with_columns(new_columns)
    .with_constraint_name_opt(new.name.as_deref())
    .with_mitigation(mitigation);
    findings.push(finding);
}

/// `risk/add-fk-on-existing` — FK added between two tables that both
/// already existed, or an existing FK changed (neither dialect alters an
/// FK in place, so it is dropped and re-created); validation locks the
/// referencing table while every existing row is checked.
fn check_add_fk_on_existing(
    table_diff: &TableDiff,
    fk_diff: &ForeignKeyDiff,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    if fk_diff.change_kind == ChangeKind::Removed {
        return;
    }
    // Owner table must exist in `before`; modified_tables guarantees this
    // because newly created tables go to `added_tables` instead.
    if context.before_table(&table_diff.stable_id).is_none() {
        return;
    }
    let Some(new) = fk_diff.new_value.as_ref() else {
        return;
    };
    // Target table must also exist in `before`. Skip the finding when the
    // FK points at a table that is created in the same migration; an empty
    // table has nothing to validate against. Resolve the FK target on the
    // `after` side (where the FK lives) so unqualified `REFERENCES users`
    // picks up `public.users` first when added in the same migration, then
    // verify the resolved table id existed in `before`.
    let Some(target_id) = resolve_table_id(
        &context.after_tables,
        new.to_schema.as_deref(),
        &new.to_table,
        after_table.schema_name.as_deref(),
    ) else {
        return;
    };
    if context.before_table(&target_id).is_none() {
        return;
    }

    let label = new
        .name
        .clone()
        .unwrap_or_else(|| format!("({})", new.from_columns.join(",")));
    let dialect = dialect_word(context.dialect);
    let change = change_label(fk_diff.change_kind);
    let (message, mitigation) = match context.dialect {
        EffectiveDialect::Postgres => (
            format!(
                "{change} FK {label} on existing table {} ({dialect}). Adding a FK validates all existing rows under SHARE ROW EXCLUSIVE lock.",
                table_diff.table_name,
            ),
            "Use ADD CONSTRAINT ... NOT VALID, then VALIDATE CONSTRAINT in a separate transaction.",
        ),
        EffectiveDialect::Mysql => (
            format!(
                "{change} FK {label} on existing table {} ({dialect}). FK creation locks the referencing table while every existing row is checked against the parent.",
                table_diff.table_name,
            ),
            "Schedule during low-traffic windows, or stage referencing rows so validation is fast.",
        ),
        EffectiveDialect::Auto | EffectiveDialect::Sqlite => return,
    };

    let related_table_id = resolve_table_id(
        &context.after_tables,
        new.to_schema.as_deref(),
        &new.to_table,
        after_table.schema_name.as_deref(),
    );
    let mut finding = RiskFinding::new(
        ReviewRuleId::AddFkOnExisting,
        ReviewSeverity::Caution,
        message,
    )
    .with_table(&after_table.stable_id, &table_diff.table_name)
    .with_mitigation(mitigation);
    if let Some(name) = &new.name {
        finding = finding.with_fk_name(name);
    }
    if let Some(id) = related_table_id {
        finding = finding.with_related_table(id);
    }
    findings.push(finding.with_columns(new.from_columns.iter().cloned()));
}

/// `risk/alter-column-type` — existing column's data type was changed;
/// many type changes rewrite the entire table under an exclusive lock.
//
// The name carries `_lock` to keep it independent from
// `check_type_narrow`, which fires on the same `ColumnDiff::Modified`
// from a different (data-correctness) angle.
fn check_alter_column_type_lock(
    table_diff: &TableDiff,
    column_diff: &ColumnDiff,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    if column_diff.change_kind != ChangeKind::Modified {
        return;
    }
    let (Some(old), Some(new)) = (
        column_diff.old_value.as_ref(),
        column_diff.new_value.as_ref(),
    ) else {
        return;
    };
    if old.data_type.eq_ignore_ascii_case(&new.data_type) {
        return;
    }

    let dialect = dialect_word(context.dialect);
    let (message, mitigation) = match context.dialect {
        EffectiveDialect::Postgres => (
            format!(
                "Column {}.{} changed type from {} to {} ({dialect}). Many type changes rewrite the entire table under ACCESS EXCLUSIVE lock.",
                table_diff.table_name, column_diff.column_name, old.data_type, new.data_type,
            ),
            "Add a new column, backfill, swap, drop the old column; or verify the USING clause is no-rewrite.",
        ),
        EffectiveDialect::Mysql => (
            format!(
                "Column {}.{} changed type from {} to {} ({dialect}). Many type changes fall back to ALGORITHM=COPY and rewrite the entire table.",
                table_diff.table_name, column_diff.column_name, old.data_type, new.data_type,
            ),
            "Verify ALGORITHM=INPLACE, LOCK=NONE applies for this transition (5.6+); otherwise stage with a new-column / backfill / swap.",
        ),
        EffectiveDialect::Auto | EffectiveDialect::Sqlite => return,
    };

    findings.push(
        RiskFinding::new(
            ReviewRuleId::AlterColumnType,
            ReviewSeverity::Caution,
            message,
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_column(&column_diff.column_name)
        .with_mitigation(mitigation),
    );
}

/// `risk/rewrite-table` — schema change forces a full table rebuild on
/// `MySQL` 5.7-compatible engines (PK rotation or existing column drop).
//
// Operates at table-diff granularity rather than per-column /
// per-index, so the dispatcher invokes it once per modified table.
fn check_rewrite_table(
    table_diff: &TableDiff,
    before_table: Option<&Table>,
    after_table: &Table,
    context: &RuleContext<'_>,
    findings: &mut Vec<RiskFinding>,
) {
    // Dispatcher gates this rule to MySQL via dialect_scope, but be
    // explicit so direct callers cannot mis-use the helper.
    if context.dialect != EffectiveDialect::Mysql {
        return;
    }
    // Table must exist in `before`; modified_tables guarantees this and
    // newly created tables flow through `added_tables` instead.
    if before_table.is_none() {
        return;
    }

    let mitigation =
        "Schedule a maintenance window or use a tool such as gh-ost / pt-online-schema-change.";

    // PK rotation: any column whose primary-key flag flipped on Modified.
    let mut pk_rotation_columns: Vec<&str> = Vec::new();
    for diff in &table_diff.column_diffs {
        if diff.change_kind != ChangeKind::Modified {
            continue;
        }
        if let (Some(old), Some(new)) = (diff.old_value.as_ref(), diff.new_value.as_ref())
            && old.primary_key != new.primary_key
        {
            pk_rotation_columns.push(diff.column_name.as_str());
        }
    }

    if !pk_rotation_columns.is_empty() {
        // column_diffs iteration order can be non-deterministic; sort to
        // keep the message stable across runs and golden fixtures.
        pk_rotation_columns.sort_unstable();
        let columns_label = pk_rotation_columns.join(",");
        let mut finding = RiskFinding::new(
            ReviewRuleId::RewriteTable,
            ReviewSeverity::Caution,
            format!(
                "Primary key on {} is being rotated on column(s) ({columns_label}) (mysql). Pre-8.0 MySQL rebuilds the entire table; 8.0+ may still copy under ALGORITHM=COPY.",
                table_diff.table_name,
            ),
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_mitigation(mitigation);
        if pk_rotation_columns.len() == 1 {
            finding = finding.with_column(pk_rotation_columns[0]);
        }
        findings.push(finding);
    }

    // Column drops on an existing table.
    for diff in &table_diff.column_diffs {
        if diff.change_kind != ChangeKind::Removed {
            continue;
        }
        let finding = RiskFinding::new(
            ReviewRuleId::RewriteTable,
            ReviewSeverity::Caution,
            format!(
                "Dropping column {}.{} forces a table rebuild (mysql). Pre-8.0 MySQL copies the full table; 8.0+ supports INSTANT only for trailing columns.",
                table_diff.table_name, diff.column_name,
            ),
        )
        .with_table(&after_table.stable_id, &table_diff.table_name)
        .with_column(&diff.column_name)
        .with_mitigation(mitigation);
        findings.push(finding);
    }
}

/// Primary key column names as written, for finding metadata; comparisons
/// use lowercase copies instead.
fn primary_key_names(table: &Table) -> Vec<String> {
    table
        .columns
        .iter()
        .filter(|column| column.is_primary_key)
        .map(|column| column.name.clone())
        .collect()
}

/// Leading word for findings about an added or a changed constraint.
const fn change_label(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Modified => "Changed",
        ChangeKind::Added | ChangeKind::Removed => "New",
    }
}

fn same_ordered_columns(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Lower-cased dialect label used by lock-risk finding messages.
const fn dialect_word(dialect: EffectiveDialect) -> &'static str {
    match dialect {
        EffectiveDialect::Auto => "auto",
        EffectiveDialect::Postgres => "postgres",
        EffectiveDialect::Mysql => "mysql",
        EffectiveDialect::Sqlite => "sqlite",
    }
}

fn covers(set: &[String], expected: &[String]) -> bool {
    if expected.is_empty() {
        return true;
    }
    let set_lookup: HashSet<&String> = set.iter().collect();
    expected.iter().all(|c| set_lookup.contains(c))
}

fn same_column_set(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && covers(a, b)
}

fn fk_columns_are_indexed(table: &Table, fk_cols: &[String]) -> bool {
    if fk_cols.is_empty() {
        return true;
    }
    let pk_cols: Vec<&String> = table
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| &c.name)
        .collect();
    if column_list_has_prefix(
        &pk_cols.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        fk_cols,
    ) {
        return true;
    }
    table
        .indexes
        .iter()
        .any(|idx| index_covers_prefix(idx, fk_cols))
}

fn column_list_has_prefix(index_cols: &[&str], fk_cols: &[String]) -> bool {
    if index_cols.len() < fk_cols.len() {
        return false;
    }
    index_cols
        .iter()
        .zip(fk_cols.iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Returns whether the ordered index key parts start with `fk_cols`. An
/// expression or prefix-indexed key part in a leading position never matches,
/// so a functional or prefix index does not spuriously satisfy coverage.
fn index_covers_prefix(idx: &crate::model::Index, fk_cols: &[String]) -> bool {
    // A partial index only covers rows matching its predicate, so it cannot
    // satisfy the FK lookup for every referencing row.
    if idx.predicate.is_some() {
        return false;
    }
    let slots = idx.full_key_slots();
    if slots.len() < fk_cols.len() {
        return false;
    }
    slots
        .iter()
        .zip(fk_cols.iter())
        .all(|(slot, fk)| slot.is_some_and(|name| name.eq_ignore_ascii_case(fk)))
}

/// Resolve the stable id of the table referenced as
/// `schema_name.table_name` from a table in `owner_schema`. Returns `None`
/// when the reference is missing or ambiguous. See
/// [`TableLookup::resolve`] for the resolution order.
fn resolve_table_id(
    tables: &TableLookup<'_>,
    schema_name: Option<&str>,
    table_name: &str,
    owner_schema: Option<&str>,
) -> Option<String> {
    match tables.resolve(owner_schema, schema_name, table_name) {
        ForeignKeyTargetResolution::Found(table) => Some(table.stable_id.clone()),
        ForeignKeyTargetResolution::Missing | ForeignKeyTargetResolution::Ambiguous => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff_schemas;
    use crate::model::{
        Column, ColumnId, Index as ModelIndex, ReferentialAction, Schema, Table, TableId,
    };

    fn col(name: &str, dtype: &str, nullable: bool, pk: bool) -> Column {
        Column {
            id: ColumnId(0),
            name: name.into(),
            data_type: dtype.into(),
            nullable,
            is_primary_key: pk,
            comment: None,
            enum_values: None,
            semantics: crate::model::ColumnSemantics::default(),
        }
    }

    fn fk(
        name: &str,
        from: &[&str],
        to_table: &str,
        to: &[&str],
        on_delete: ReferentialAction,
    ) -> ForeignKey {
        ForeignKey {
            name: Some(name.into()),
            from_columns: from.iter().map(|c| (*c).to_string()).collect(),
            to_schema: None,
            to_table: to_table.into(),
            to_columns: to.iter().map(|c| (*c).to_string()).collect(),
            on_delete,
            on_update: ReferentialAction::NoAction,
        }
    }

    fn index(name: &str, columns: &[&str], unique: bool) -> ModelIndex {
        ModelIndex::from_columns(
            Some(name.into()),
            columns.iter().map(|c| (*c).to_string()),
            unique,
        )
    }

    fn table(
        name: &str,
        columns: Vec<Column>,
        foreign_keys: Vec<ForeignKey>,
        indexes: Vec<ModelIndex>,
    ) -> Table {
        Table {
            id: TableId(name.len() as u64),
            stable_id: name.into(),
            schema_name: None,
            name: name.into(),
            columns,
            foreign_keys,
            indexes,
            primary_key_name: None,
            check_constraints: Vec::new(),
            comment: None,
        }
    }

    fn table_in(
        schema: &str,
        name: &str,
        columns: Vec<Column>,
        foreign_keys: Vec<ForeignKey>,
        indexes: Vec<ModelIndex>,
    ) -> Table {
        Table {
            id: TableId(format!("{schema}.{name}").len() as u64),
            stable_id: format!("{schema}.{name}"),
            schema_name: Some(schema.into()),
            name: name.into(),
            columns,
            foreign_keys,
            indexes,
            primary_key_name: None,
            check_constraints: Vec::new(),
            comment: None,
        }
    }

    fn run_all(before: &Schema, after: &Schema) -> Vec<RiskFinding> {
        let diff = diff_schemas(before, after);
        run_rules(
            &diff,
            before,
            after,
            ReviewRuleId::all_rules(),
            EffectiveDialect::Auto,
        )
    }

    fn schema(tables: Vec<Table>) -> Schema {
        Schema {
            tables,
            views: vec![],
            enums: vec![],
        }
    }

    fn rule_count(findings: &[RiskFinding], rule: ReviewRuleId) -> usize {
        findings.iter().filter(|f| f.rule_id == rule).count()
    }

    fn run_with_dialect(
        before: &Schema,
        after: &Schema,
        dialect: EffectiveDialect,
    ) -> Vec<RiskFinding> {
        let diff = diff_schemas(before, after);
        run_rules(&diff, before, after, ReviewRuleId::all_rules(), dialect)
    }

    #[test]
    fn drop_column_referenced_breaking_when_fk_remains() {
        let users = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_email_idx", &["user_email"], false)],
        );
        let before = Schema {
            tables: vec![users, orders.clone()],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropColumnReferenced)
            .expect("expected DropColumnReferenced finding");
        assert_eq!(drop.severity, ReviewSeverity::Breaking);
        assert_eq!(drop.column_name.as_deref(), Some("email"));
    }

    #[test]
    fn drop_partial_unique_index_does_not_escalate_to_breaking() {
        // A partial UNIQUE index does not enforce uniqueness over every row, so
        // dropping it must not be promoted to Breaking merely because an FK
        // references the same columns; it stays a Warning.
        let mut partial_unique = index("users_email_uidx", &["email"], true);
        partial_unique.predicate = Some("email IS NOT NULL".to_string());
        let users = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![partial_unique],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_email_idx", &["user_email"], false)],
        );
        let before = Schema {
            tables: vec![users, orders.clone()],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("expected DropPkOrUnique finding for the dropped unique index");
        assert_eq!(
            drop.severity,
            ReviewSeverity::Warning,
            "dropping a partial unique index must not escalate to Breaking"
        );
    }

    #[test]
    fn degrade_full_unique_to_partial_is_uniqueness_loss() {
        // `UNIQUE(code)` -> `UNIQUE(code) WHERE active` keeps `unique = true` but
        // loses the full-uniqueness guarantee, so a remaining FK referencing
        // `code` must still be flagged as Breaking.
        let mut partial = index("users_code_uidx", &["code"], true);
        partial.predicate = Some("active".to_string());
        let users_before = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("code", "TEXT", false, false),
            ],
            vec![],
            vec![index("users_code_uidx", &["code"], true)],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_code", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_code_fkey",
                &["user_code"],
                "users",
                &["code"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_code_idx", &["user_code"], false)],
        );
        let before = Schema {
            tables: vec![users_before, orders.clone()],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("code", "TEXT", false, false),
            ],
            vec![],
            vec![partial],
        );
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("degrading a full UNIQUE to partial should be a uniqueness loss");
        assert_eq!(
            drop.severity,
            ReviewSeverity::Breaking,
            "losing full uniqueness while an FK still references it is Breaking"
        );
    }

    #[test]
    fn widen_full_unique_column_set_is_uniqueness_loss() {
        // `UNIQUE(code)` -> `UNIQUE(code, tenant_id)` keeps a full UNIQUE but
        // drops the `code`-alone guarantee, so an FK on `code` is still Breaking.
        let users_before = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("code", "TEXT", false, false),
                col("tenant_id", "BIGINT", false, false),
            ],
            vec![],
            vec![index("users_code_uidx", &["code"], true)],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_code", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_code_fkey",
                &["user_code"],
                "users",
                &["code"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_code_idx", &["user_code"], false)],
        );
        let before = Schema {
            tables: vec![users_before, orders.clone()],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("code", "TEXT", false, false),
                col("tenant_id", "BIGINT", false, false),
            ],
            vec![],
            vec![index("users_code_uidx", &["code", "tenant_id"], true)],
        );
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("widening a full UNIQUE column set should be a uniqueness loss");
        assert_eq!(drop.severity, ReviewSeverity::Breaking);
    }

    #[test]
    fn add_prefix_unique_not_suppressed_by_existing_full_unique() {
        // Adding `UNIQUE(email(10))` is not covered by an existing
        // `UNIQUE(email)`: distinct emails can share a 10-char prefix, so the
        // new prefix constraint can still fail and must be warned about.
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_email_key", &["email"], true)],
            )],
            ..Default::default()
        };
        let prefix_unique = ModelIndex {
            name: Some("users_email_prefix_key".to_string()),
            key_parts: vec![crate::model::IndexKey::Column(crate::model::IndexColumn {
                name: "email".to_string(),
                order: None,
                nulls: None,
                prefix_length: Some(10),
            })],
            is_unique: true,
            predicate: None,
            included_columns: Vec::new(),
            method: None,
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_email_key", &["email"], true), prefix_unique],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::AddUniqueOnExisting),
            "adding a prefix UNIQUE must warn even when a full UNIQUE on the column exists: {findings:?}"
        );
    }

    #[test]
    fn add_partial_unique_suppressed_by_existing_full_unique() {
        // Adding `UNIQUE(email) WHERE active` atop an existing `UNIQUE(email)`
        // introduces no new invariant: full uniqueness already covers the
        // partial subset, so no existing row can fail.
        let users = |extra: Vec<ModelIndex>| {
            let mut indexes = vec![index("users_email_key", &["email"], true)];
            indexes.extend(extra);
            table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                indexes,
            )
        };
        let before = Schema {
            tables: vec![users(vec![])],
            ..Default::default()
        };
        let mut partial = index("users_email_active_key", &["email"], true);
        partial.predicate = Some("active".to_string());
        let after = Schema {
            tables: vec![users(vec![partial])],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddUniqueOnExisting),
            "a partial UNIQUE atop a full UNIQUE on the same column must be suppressed: {findings:?}"
        );
    }

    #[test]
    fn drop_prefix_unique_not_suppressed_by_remaining_full_unique() {
        // A remaining `UNIQUE(email)` does not replace a dropped
        // `UNIQUE(email(10))`: whole-column uniqueness does not guarantee prefix
        // uniqueness, so the loss must still be reported.
        let prefix_unique = ModelIndex {
            name: Some("users_email_prefix_key".to_string()),
            key_parts: vec![crate::model::IndexKey::Column(crate::model::IndexColumn {
                name: "email".to_string(),
                order: None,
                nulls: None,
                prefix_length: Some(10),
            })],
            is_unique: true,
            predicate: None,
            included_columns: Vec::new(),
            method: None,
        };
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_email_key", &["email"], true), prefix_unique],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_email_key", &["email"], true)],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropPkOrUnique),
            "dropping a prefix UNIQUE is not replaced by a full UNIQUE: {findings:?}"
        );
    }

    #[test]
    fn add_mixed_expression_unique_suppressed_by_leading_plain_unique() {
        // Adding `UNIQUE(id, lower(email))` atop an existing `UNIQUE(id)`
        // introduces no new invariant: uniqueness on `id` alone already makes
        // the composite unique, so no existing row can fail.
        let columns = || {
            vec![
                col("id", "BIGINT", false, false),
                col("email", "TEXT", false, false),
            ]
        };
        let before = Schema {
            tables: vec![table(
                "users",
                columns(),
                vec![],
                vec![index("users_id_key", &["id"], true)],
            )],
            ..Default::default()
        };
        let mixed = ModelIndex {
            name: Some("users_id_lower_email_key".to_string()),
            key_parts: vec![
                crate::model::IndexKey::Column(crate::model::IndexColumn {
                    name: "id".to_string(),
                    order: None,
                    nulls: None,
                    prefix_length: None,
                }),
                crate::model::IndexKey::Expression("lower(email)".to_string()),
            ],
            is_unique: true,
            predicate: None,
            included_columns: Vec::new(),
            method: None,
        };
        let after = Schema {
            tables: vec![table(
                "users",
                columns(),
                vec![],
                vec![index("users_id_key", &["id"], true), mixed],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddUniqueOnExisting),
            "UNIQUE(id, lower(email)) atop UNIQUE(id) must be suppressed: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_silenced_when_fk_also_dropped() {
        let users = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders_after],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropColumnReferenced),
            "FK is dropped in same migration; rule should not fire"
        );
    }

    #[test]
    fn drop_column_referenced_silenced_when_fk_modified_to_other_column() {
        // Same migration: drop users.email, add users.new_email, and
        // retarget orders.user_email_fkey from email to new_email.
        // The Modified FK's old shape (referencing email) is gone, so the
        // drop is safe and the rule should not fire.
        let users = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("new_email", "TEXT", false, false),
            ],
            vec![],
            vec![index("users_new_email_key", &["new_email"], true)],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["new_email"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders_after],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropColumnReferenced),
            "FK is retargeted in same migration; drop-column-referenced should not fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_breaking_when_fk_only_changes_action() {
        // FK is `Modified` (on_delete flips NoAction → Cascade) but still
        // references the same dropped column. The reference shape did not
        // move, so the FK must NOT count as "removed" — drop-column-referenced
        // must still fire on the dangerous drop.
        let users = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::Cascade,
            )],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders_after],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "FK still references dropped column; drop-column-referenced must fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_table_referenced_breaking_when_fk_remains() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders.clone()],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![orders],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropTableReferenced)
            .expect("expected DropTableReferenced finding");
        assert_eq!(drop.severity, ReviewSeverity::Breaking);
        assert_eq!(drop.table_name.as_deref(), Some("users"));
    }

    #[test]
    fn drop_table_referenced_resolves_unqualified_homonym() {
        // `orders` is unqualified and references bare `users`. With both an
        // unqualified `users` and `auth.users` present, the reference must
        // resolve to the unqualified table instead of being treated as
        // ambiguous and skipped.
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let auth_users = table_in(
            "auth",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, auth_users.clone(), orders.clone()],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![auth_users, orders],
            ..Default::default()
        };

        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropTableReferenced)
            .expect("expected DropTableReferenced finding");
        assert_eq!(drop.table_name.as_deref(), Some("users"));
    }

    #[test]
    fn drop_table_breaking_without_references() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let audit = table(
            "audit_log",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let before = Schema {
            tables: vec![users.clone(), audit],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert_eq!(findings.len(), 1, "got: {findings:?}");
        let drop = &findings[0];
        assert_eq!(drop.rule_id, ReviewRuleId::DropTable);
        assert_eq!(drop.severity, ReviewSeverity::Breaking);
        assert_eq!(drop.table_id.as_deref(), Some("audit_log"));
        assert_eq!(drop.table_name.as_deref(), Some("audit_log"));
    }

    #[test]
    fn drop_table_fires_alongside_drop_table_referenced() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders.clone()],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![orders],
            ..Default::default()
        };
        let rules: Vec<_> = run_all(&before, &after)
            .into_iter()
            .map(|f| f.rule_id)
            .collect();
        assert!(rules.contains(&ReviewRuleId::DropTable), "got: {rules:?}");
        assert!(
            rules.contains(&ReviewRuleId::DropTableReferenced),
            "got: {rules:?}"
        );
    }

    #[test]
    fn drop_column_breaking_without_references() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("nickname", "TEXT", true, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![col("id", "BIGINT", false, true)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert_eq!(findings.len(), 1, "got: {findings:?}");
        let drop = &findings[0];
        assert_eq!(drop.rule_id, ReviewRuleId::DropColumn);
        assert_eq!(drop.severity, ReviewSeverity::Breaking);
        assert_eq!(drop.table_id.as_deref(), Some("users"));
        assert_eq!(drop.column_name.as_deref(), Some("nickname"));
    }

    #[test]
    fn drop_column_skips_generated_column() {
        let mut full_name = col("full_name", "TEXT", true, false);
        full_name.semantics.generated = Some(crate::model::GeneratedColumn {
            expression: "first_name || last_name".into(),
            stored: true,
        });
        let base = vec![
            col("id", "BIGINT", false, true),
            col("first_name", "TEXT", true, false),
            col("last_name", "TEXT", true, false),
        ];
        let mut before_columns = base.clone();
        before_columns.push(full_name);
        let before = Schema {
            tables: vec![table("users", before_columns, vec![], vec![])],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table("users", base, vec![], vec![])],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropColumn),
            "generated column drop loses no stored data, got: {findings:?}"
        );
    }

    fn named_enum(name: &str, values: &[&str]) -> Enum {
        Enum {
            id: name.into(),
            schema_name: None,
            name: name.into(),
            values: values.iter().map(|v| (*v).to_string()).collect(),
        }
    }

    fn inline_enum_col(name: &str, values: &[&str]) -> Column {
        let mut column = col(
            name,
            &format!("enum({})", quoted_list(values).replace(", ", ",")),
            true,
            false,
        );
        column.enum_values = Some(values.iter().map(|v| (*v).to_string()).collect());
        column
    }

    #[test]
    fn drop_named_enum_value_breaking_per_using_column() {
        let columns = vec![
            col("id", "BIGINT", false, true),
            col("status", "status", true, false),
            col("history", "status[]", true, false),
            col("note", "TEXT", true, false),
        ];
        let before = Schema {
            tables: vec![table("orders", columns.clone(), vec![], vec![])],
            enums: vec![named_enum("status", &["new", "paid", "void", "done"])],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table("orders", columns, vec![], vec![])],
            enums: vec![named_enum("status", &["new", "done"])],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let columns: Vec<_> = findings
            .iter()
            .filter(|f| f.rule_id == ReviewRuleId::DropEnumValue)
            .map(|f| f.column_name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(columns, ["status", "history"], "got: {findings:?}");
        let finding = &findings[0];
        assert_eq!(finding.severity, ReviewSeverity::Breaking);
        assert_eq!(finding.table_id.as_deref(), Some("orders"));
        assert!(
            finding.message.contains("'paid', 'void'"),
            "removed values follow the original order: {}",
            finding.message
        );
    }

    #[test]
    fn drop_named_enum_value_ignores_unused_enum_and_new_tables() {
        let before = Schema {
            enums: vec![named_enum("status", &["new", "paid"])],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("status", "status", true, false),
                ],
                vec![],
                vec![],
            )],
            enums: vec![named_enum("status", &["new"])],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropEnumValue),
            "no existing column holds the enum, got: {findings:?}"
        );
    }

    #[test]
    fn drop_named_enum_value_ignores_added_and_reordered_values() {
        let columns = vec![
            col("id", "BIGINT", false, true),
            col("status", "status", true, false),
        ];
        let before = Schema {
            tables: vec![table("orders", columns.clone(), vec![], vec![])],
            enums: vec![named_enum("status", &["new", "paid"])],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table("orders", columns, vec![], vec![])],
            enums: vec![named_enum("status", &["paid", "new", "void"])],
            ..Default::default()
        };
        assert!(run_all(&before, &after).is_empty());
    }

    #[test]
    fn drop_inline_enum_value_breaking() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    inline_enum_col("status", &["new", "paid", "done"]),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    inline_enum_col("status", &["new", "done", "void"]),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings: Vec<_> = run_all(&before, &after)
            .into_iter()
            .filter(|f| f.rule_id == ReviewRuleId::DropEnumValue)
            .collect();
        assert_eq!(findings.len(), 1, "got: {findings:?}");
        assert_eq!(findings[0].severity, ReviewSeverity::Breaking);
        assert_eq!(findings[0].column_name.as_deref(), Some("status"));
        assert!(findings[0].message.contains("'paid'"));
        assert!(!findings[0].message.contains("'void'"));
    }

    #[test]
    fn drop_inline_enum_value_skips_conversion_to_text() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    inline_enum_col("status", &["new", "paid"]),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("status", "VARCHAR(255)", true, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        assert!(
            run_all(&before, &after)
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropEnumValue)
        );
    }

    #[test]
    fn drop_named_enum_value_ignores_column_that_just_switched_to_enum() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("status", "TEXT", true, false),
                ],
                vec![],
                vec![],
            )],
            enums: vec![named_enum("status", &["new", "paid"])],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("status", "status", true, false),
                ],
                vec![],
                vec![],
            )],
            enums: vec![named_enum("status", &["new"])],
            ..Default::default()
        };
        assert!(
            run_all(&before, &after)
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropEnumValue),
            "the column held text before, not the enum"
        );
    }

    #[test]
    fn drop_rules_follow_tables_renamed_under_a_stable_id() {
        let columns = |extra: bool| {
            let mut columns = vec![
                col("id", "BIGINT", false, true),
                col("status", "status", true, false),
            ];
            if extra {
                columns.push(col("legacy", "TEXT", true, false));
            }
            columns
        };
        let mut before_table = table("orders", columns(true), vec![], vec![]);
        before_table.stable_id = "tbl_orders".into();
        let mut after_table = table("purchase_orders", columns(false), vec![], vec![]);
        after_table.stable_id = "tbl_orders".into();
        let before = Schema {
            tables: vec![before_table],
            enums: vec![named_enum("status", &["new", "paid"])],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![after_table],
            enums: vec![named_enum("status", &["new"])],
            ..Default::default()
        };
        let mut rules: Vec<_> = run_all(&before, &after)
            .into_iter()
            .map(|f| (f.rule_id, f.column_name))
            .collect();
        rules.sort();
        assert_eq!(
            rules,
            [
                (ReviewRuleId::DropColumn, Some("legacy".to_string())),
                (ReviewRuleId::DropEnumValue, Some("status".to_string())),
            ]
        );
    }

    #[test]
    fn type_name_parts_unquotes_identifiers() {
        assert_eq!(
            type_name_parts(r#"auth."Order.Status"[]"#),
            Some(vec!["auth".to_string(), "Order.Status".to_string()])
        );
        assert_eq!(
            type_name_parts(r#""a""b""#),
            Some(vec![r#"a"b"#.to_string()])
        );
        assert_eq!(type_name_parts(r#""open"#), None);
        assert_eq!(
            type_name_parts("status[][3]"),
            Some(vec!["status".to_string()])
        );
    }

    #[test]
    fn column_uses_enum_respects_schema_qualification() {
        let mut auth_status = named_enum("status", &["a"]);
        auth_status.schema_name = Some("auth".into());
        let public_table = table_in("public", "orders", vec![], vec![], vec![]);
        let auth_table = table_in("auth", "users", vec![], vec![], vec![]);
        let bare = col("s", "status", true, false);
        let qualified = col("s", "AUTH.status", true, false);
        let quoted = col("s", r#""auth"."STATUS""#, true, false);
        assert!(column_uses_enum(&bare, &auth_table, &auth_status));
        assert!(column_uses_enum(&quoted, &public_table, &auth_status));
        assert!(!column_uses_enum(&bare, &public_table, &auth_status));
        assert!(column_uses_enum(&qualified, &public_table, &auth_status));
        assert!(!column_uses_enum(
            &col("s", "other.status", true, false),
            &auth_table,
            &auth_status
        ));
    }

    #[test]
    fn add_not_null_on_existing_warns() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![col("id", "BIGINT", false, true)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddNotNullOnExisting)
            .expect("expected AddNotNullOnExisting finding");
        assert_eq!(f.severity, ReviewSeverity::Warning);
        assert_eq!(f.column_name.as_deref(), Some("tenant_id"));
    }

    #[test]
    fn add_not_null_on_new_table_does_not_fire() {
        let before = Schema::default();
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddNotNullOnExisting)
        );
    }

    #[test]
    fn type_narrow_breaking_for_varchar_shrink() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("username", "VARCHAR(100)", true, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("username", "VARCHAR(50)", true, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::TypeNarrow)
            .expect("expected TypeNarrow finding");
        assert_eq!(f.severity, ReviewSeverity::Breaking);
    }

    #[test]
    fn type_narrow_does_not_fire_for_widen() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![col("username", "VARCHAR(50)", true, false)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![col("username", "VARCHAR(100)", true, false)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::TypeNarrow)
        );
    }

    #[test]
    fn type_narrow_breaking_for_text_to_varchar() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![col("bio", "TEXT", true, false)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![col("bio", "VARCHAR(255)", true, false)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::TypeNarrow)
            .expect("expected TypeNarrow finding for TEXT -> VARCHAR(n)");
        assert_eq!(f.severity, ReviewSeverity::Breaking);
    }

    #[test]
    fn detect_type_narrowing_flags_unbounded_to_bounded() {
        assert!(detect_type_narrowing("TEXT", "VARCHAR(255)").is_some());
        assert!(detect_type_narrowing("clob", "char(10)").is_some());
        // Postgres VARCHAR without a length is unbounded; adding one narrows.
        assert!(detect_type_narrowing("VARCHAR", "VARCHAR(50)").is_some());
    }

    #[test]
    fn detect_type_narrowing_ignores_bounded_to_unbounded() {
        assert!(detect_type_narrowing("VARCHAR(50)", "TEXT").is_none());
        assert!(detect_type_narrowing("VARCHAR(50)", "VARCHAR").is_none());
    }

    #[test]
    fn detect_type_narrowing_handles_character_full_spelling() {
        assert!(detect_type_narrowing("CHARACTER(10)", "CHARACTER(5)").is_some());
        assert!(detect_type_narrowing("CHARACTER VARYING(10)", "CHARACTER VARYING(5)").is_some());
        assert!(detect_type_narrowing("CHARACTER(5)", "CHARACTER(10)").is_none());
    }

    #[test]
    fn detect_type_narrowing_treats_bare_char_as_length_one() {
        // Bare CHAR / CHARACTER is CHAR(1): widening to CHAR(2) must not fire,
        // shrinking from CHAR(2) must fire.
        assert!(detect_type_narrowing("CHAR", "CHAR(2)").is_none());
        assert!(detect_type_narrowing("CHARACTER", "CHAR(2)").is_none());
        assert!(detect_type_narrowing("CHAR(2)", "CHAR").is_some());
        // Bare VARCHAR / CHARACTER VARYING stays unbounded.
        assert!(detect_type_narrowing("VARCHAR", "VARCHAR(50)").is_some());
        assert!(detect_type_narrowing("VARCHAR(50)", "VARCHAR").is_none());
    }

    #[test]
    fn detect_type_narrowing_compares_numeric_integer_and_fraction_digits() {
        assert!(detect_type_narrowing("NUMERIC(10,2)", "NUMERIC(8,2)").is_some());
        assert!(detect_type_narrowing("NUMERIC(10,2)", "NUMERIC(10,1)").is_some());
        // Same precision with a larger scale drops integer digits (8 -> 6).
        assert!(detect_type_narrowing("NUMERIC(10,2)", "NUMERIC(10,4)").is_some());
        assert!(detect_type_narrowing("NUMERIC(10,2)", "NUMERIC(12,4)").is_none());
        assert!(detect_type_narrowing("NUMERIC(10,2)", "NUMERIC(11,2)").is_none());
        // A missing scale is 0.
        assert!(detect_type_narrowing("DECIMAL(10)", "DECIMAL(5)").is_some());
        assert!(detect_type_narrowing("DECIMAL(10)", "DECIMAL(10,2)").is_some());
        assert!(detect_type_narrowing("DECIMAL(10)", "DECIMAL(12,2)").is_none());
        assert!(detect_type_narrowing("NUMERIC(10, 0)", "NUMERIC(10)").is_none());
        // Bare NUMERIC differs by dialect, so it is not compared.
        assert!(detect_type_narrowing("NUMERIC", "NUMERIC(10,2)").is_none());
        assert!(detect_type_narrowing("NUMERIC(10,2,1)", "NUMERIC(1,0)").is_none());
    }

    #[test]
    fn detect_type_narrowing_ranks_mediumint_and_ignores_modifiers() {
        // MEDIUMINT sits between SMALLINT and INT.
        assert!(detect_type_narrowing("INT", "MEDIUMINT").is_some());
        assert!(detect_type_narrowing("MEDIUMINT", "SMALLINT").is_some());
        assert!(detect_type_narrowing("MEDIUMINT", "INT").is_none());
        // Display width / UNSIGNED / ZEROFILL must not defeat the width match.
        assert!(detect_type_narrowing("BIGINT(20) UNSIGNED", "INT UNSIGNED").is_some());
        assert!(detect_type_narrowing("BIGINT UNSIGNED ZEROFILL", "SMALLINT").is_some());
        assert!(detect_type_narrowing("INT(11)", "INT").is_none());
    }

    #[test]
    fn detect_type_narrowing_compares_integer_ranges_with_signedness() {
        // Signed -> unsigned loses negative values at any width.
        assert!(detect_type_narrowing("INT", "INT UNSIGNED").is_some());
        assert!(detect_type_narrowing("INT", "BIGINT UNSIGNED").is_some());
        assert!(detect_type_narrowing("TINYINT", "BIGINT ZEROFILL").is_some());
        // Unsigned -> signed of the same width loses the upper half.
        assert!(detect_type_narrowing("BIGINT UNSIGNED", "BIGINT").is_some());
        assert!(detect_type_narrowing("INT UNSIGNED", "INT").is_some());
        // A wider signed type holds the whole unsigned range.
        assert!(detect_type_narrowing("INT UNSIGNED", "BIGINT").is_none());
        assert!(detect_type_narrowing("SMALLINT UNSIGNED", "MEDIUMINT").is_none());
        assert!(detect_type_narrowing("INT UNSIGNED", "INT UNSIGNED ZEROFILL").is_none());
    }

    #[test]
    fn drop_pk_breaking_with_referencing_fk() {
        let users_before = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users_before, orders.clone()],
            ..Default::default()
        };
        let users_after = table(
            "users",
            vec![col("id", "BIGINT", false, false)],
            vec![],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("expected DropPkOrUnique finding");
        assert_eq!(f.severity, ReviewSeverity::Breaking);
    }

    #[test]
    fn drop_unique_index_warns_without_replacement() {
        let users_before = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", false, false),
            ],
            vec![],
            vec![index("users_email_key", &["email"], true)],
        );
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", false, false),
            ],
            vec![],
            vec![],
        );
        let before = Schema {
            tables: vec![users_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users_after],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("expected DropPkOrUnique finding for index");
        assert_eq!(f.severity, ReviewSeverity::Warning);
    }

    #[test]
    fn key_findings_keep_column_names_as_written() {
        let before = schema(vec![table(
            "users",
            vec![col("UserID", "int", false, false)],
            vec![],
            vec![],
        )]);
        let after = schema(vec![table(
            "users",
            vec![col("UserID", "int", false, true)],
            vec![],
            vec![],
        )]);
        let findings = run_all(&before, &after);
        let added_pk = findings
            .iter()
            .find(|finding| finding.rule_id == ReviewRuleId::AddUniqueOnExisting)
            .expect("adding a primary key on existing rows is reported");
        assert_eq!(added_pk.columns, ["UserID"]);
        assert_eq!(added_pk.column_name.as_deref(), Some("UserID"));
    }

    #[test]
    fn pk_widened_to_composite_breaks_existing_fk() {
        // Before: users(id PK, tenant_id) — orders.user_id REFERENCES users(id).
        // After: users(id, tenant_id, PRIMARY KEY (id, tenant_id)) — composite PK.
        // The original `(id)` is no longer guaranteed unique, so the existing
        // FK that targets just `(id)` is unsupportable.
        let users_before = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("tenant_id", "BIGINT", false, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("tenant_id", "BIGINT", false, true),
            ],
            vec![],
            vec![],
        );
        let before = Schema {
            tables: vec![users_before, orders.clone()],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("expected DropPkOrUnique finding for PK widening");
        assert_eq!(f.severity, ReviewSeverity::Breaking);
        assert_eq!(f.table_name.as_deref(), Some("users"));
    }

    #[test]
    fn pk_widened_suppressed_when_unique_on_original_columns() {
        // Same as above but after schema retains a UNIQUE index on the
        // original `(id)` column set, so the FK still resolves.
        let users_before = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("tenant_id", "BIGINT", false, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("tenant_id", "BIGINT", false, true),
            ],
            vec![],
            vec![index("users_id_key", &["id"], true)],
        );
        let before = Schema {
            tables: vec![users_before, orders.clone()],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            !findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropPkOrUnique),
            "PK widening should be suppressed when a UNIQUE index covers the original PK columns, got: {findings:?}"
        );
    }

    #[test]
    fn drop_composite_pk_suppressed_when_unique_subset_remains() {
        // Dropping PRIMARY KEY(id, tenant_id) while a UNIQUE(id) index
        // remains is not a uniqueness loss: uniqueness on (id) implies
        // uniqueness on the wider (id, tenant_id) set. Set-equality coverage
        // missed this subset case and produced a false positive.
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("tenant_id", "BIGINT", false, true),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![index("users_id_key", &["id"], true)],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropPkOrUnique),
            "dropping a composite PK must not warn when a UNIQUE subset index remains; got {findings:?}"
        );
    }

    #[test]
    fn narrow_composite_pk_to_subset_suppressed() {
        // PRIMARY KEY(id, tenant_id) narrowed to PRIMARY KEY(id). id alone is
        // now unique, so the original (id, tenant_id) set stays unique. This
        // requires folding the after PK columns into the coverage check; the
        // old index-only check reported a false positive.
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("tenant_id", "BIGINT", false, true),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropPkOrUnique),
            "narrowing a composite PK to a unique subset must not warn; got {findings:?}"
        );
    }

    #[test]
    fn drop_unique_index_suppressed_when_replaced_by_pk() {
        // Dropping UNIQUE(email) while email becomes the PRIMARY KEY keeps the
        // uniqueness guarantee. The parser records PKs via is_primary_key (no
        // synthetic unique index), so the coverage check must consider PK
        // columns, not just table.indexes.
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_email_key", &["email"], true)],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("email", "TEXT", false, true),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropPkOrUnique),
            "dropping a UNIQUE index replaced by a PRIMARY KEY on the same column must not warn; got {findings:?}"
        );
    }

    #[test]
    fn drop_unique_index_breaking_when_fk_references_unique_columns() {
        let users_before = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", false, false),
            ],
            vec![],
            vec![index("users_email_key", &["email"], true)],
        );
        let users_after = table(
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", false, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", false, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_email_idx", &["user_email"], false)],
        );
        let before = Schema {
            tables: vec![users_before, orders.clone()],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users_after, orders],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("expected DropPkOrUnique finding for index drop with referencing FK");
        assert_eq!(f.severity, ReviewSeverity::Breaking);
    }

    #[test]
    fn drop_column_referenced_by_self_fk_target_is_breaking() {
        let categories_before = table(
            "categories",
            vec![
                col("id", "BIGINT", false, true),
                col("code", "TEXT", false, false),
                col("parent_code", "TEXT", true, false),
            ],
            vec![fk(
                "categories_parent_fkey",
                &["parent_code"],
                "categories",
                &["code"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let categories_after = table(
            "categories",
            vec![
                col("id", "BIGINT", false, true),
                col("parent_code", "TEXT", true, false),
            ],
            vec![fk(
                "categories_parent_fkey",
                &["parent_code"],
                "categories",
                &["code"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![categories_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![categories_after],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| {
                f.rule_id == ReviewRuleId::DropColumnReferenced
                    && f.column_name.as_deref() == Some("code")
            })
            .expect("expected DropColumnReferenced finding for self-FK target column");
        assert_eq!(f.severity, ReviewSeverity::Breaking);
    }

    #[test]
    fn add_unique_on_existing_warns() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_email_key", &["email"], true)],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddUniqueOnExisting)
            .expect("expected AddUniqueOnExisting finding");
        assert_eq!(f.severity, ReviewSeverity::Warning);
    }

    fn modified_unique_findings(before_idx: ModelIndex, after_idx: ModelIndex) -> Vec<RiskFinding> {
        let users = |idx: ModelIndex| {
            table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("tenant_id", "BIGINT", false, false),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![idx],
            )
        };
        let before = Schema {
            tables: vec![users(before_idx)],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users(after_idx)],
            ..Default::default()
        };
        run_all(&before, &after)
            .into_iter()
            .filter(|f| f.rule_id == ReviewRuleId::AddUniqueOnExisting)
            .collect()
    }

    #[test]
    fn modified_index_becoming_unique_warns() {
        let findings = modified_unique_findings(
            index("users_email_idx", &["email"], false),
            index("users_email_idx", &["email"], true),
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, ReviewSeverity::Warning);
        assert!(findings[0].message.contains("does not guarantee"));
    }

    #[test]
    fn modified_unique_narrowing_key_warns() {
        let findings = modified_unique_findings(
            index("users_tenant_email_key", &["tenant_id", "email"], true),
            index("users_tenant_email_key", &["email"], true),
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
    }

    #[test]
    fn modified_unique_dropping_predicate_warns() {
        let mut partial = index("users_email_key", &["email"], true);
        partial.predicate = Some("deleted_at IS NULL".to_string());
        let findings =
            modified_unique_findings(partial, index("users_email_key", &["email"], true));
        assert_eq!(findings.len(), 1, "{findings:?}");
    }

    #[test]
    fn modified_unique_widening_key_is_suppressed() {
        let findings = modified_unique_findings(
            index("users_email_key", &["email"], true),
            index("users_email_key", &["tenant_id", "email"], true),
        );
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn modified_unique_method_only_change_is_suppressed() {
        let mut partial = index("users_email_key", &["email"], true);
        partial.predicate = Some("deleted_at IS NULL".to_string());
        let mut hashed = partial.clone();
        hashed.method = Some("hash".to_string());
        let findings = modified_unique_findings(partial, hashed);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn modified_unique_predicate_literal_case_change_warns() {
        let with_predicate = |predicate: &str, columns: &[&str]| {
            let mut idx = index("users_email_key", columns, true);
            idx.predicate = Some(predicate.to_string());
            idx
        };
        let findings = modified_unique_findings(
            with_predicate("status = 'A'", &["email"]),
            with_predicate("status = 'a'", &["tenant_id", "email"]),
        );
        assert_eq!(findings.len(), 1, "{findings:?}");
    }

    #[test]
    fn modified_unique_already_covered_by_pk_is_suppressed() {
        let findings = modified_unique_findings(
            index("users_id_email_idx", &["id", "email"], false),
            index("users_id_email_idx", &["id", "email"], true),
        );
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn add_unique_suppressed_when_column_set_already_pk() {
        // Replacing PRIMARY KEY(id) with UNIQUE(id) introduces no new
        // uniqueness invariant — the PK already guarantees no duplicates,
        // so no row can fail the new constraint.
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("email", "TEXT", false, false),
                ],
                vec![],
                vec![index("users_id_key", &["id"], true)],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddUniqueOnExisting),
            "PK->UNIQUE on the same column set must not warn; got {findings:?}"
        );
    }

    #[test]
    fn add_unique_suppressed_when_subset_already_unique() {
        // UNIQUE(id) already exists; adding UNIQUE(id, tenant_id) does
        // not introduce a new invariant because uniqueness on (id)
        // implies uniqueness on (id, tenant_id).
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![index("users_id_key", &["id"], true)],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![
                    index("users_id_key", &["id"], true),
                    index("users_id_tenant_key", &["id", "tenant_id"], true),
                ],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddUniqueOnExisting),
            "UNIQUE(id, tenant_id) on top of existing UNIQUE(id) must not warn; got {findings:?}"
        );
    }

    #[test]
    fn add_unique_still_warns_when_no_existing_uniqueness_covers_columns() {
        // Existing UNIQUE(id, tenant_id) does NOT imply uniqueness on
        // just (id) alone, so adding UNIQUE(id) can still fail.
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![index("users_id_tenant_key", &["id", "tenant_id"], true)],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, false),
                    col("tenant_id", "BIGINT", false, false),
                ],
                vec![],
                vec![
                    index("users_id_tenant_key", &["id", "tenant_id"], true),
                    index("users_id_key", &["id"], true),
                ],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::AddUniqueOnExisting),
            "narrowing UNIQUE column set must still warn; got {findings:?}"
        );
    }

    #[test]
    fn add_cascade_delete_on_modified_fk_warns() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_idx", &["user_id"], false)],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::Cascade,
            )],
            vec![index("orders_user_idx", &["user_id"], false)],
        );
        let before = Schema {
            tables: vec![users.clone(), orders_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users, orders_after],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddCascadeDelete)
            .expect("expected AddCascadeDelete finding");
        assert_eq!(f.severity, ReviewSeverity::Warning);
    }

    #[test]
    fn fk_without_index_info_only_for_new_fk() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table(
            "orders",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users.clone(), orders_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users, orders_after],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::FkWithoutIndex)
            .expect("expected FkWithoutIndex finding");
        assert_eq!(f.severity, ReviewSeverity::Info);
    }

    #[test]
    fn fk_without_index_silenced_when_indexed() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table(
            "orders",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![index("orders_user_idx", &["user_id"], false)],
        );
        let before = Schema {
            tables: vec![users.clone(), orders_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users, orders_after],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::FkWithoutIndex)
        );
    }

    #[test]
    fn fk_without_index_not_silenced_by_prefix_index() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table(
            "orders",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let mut prefix = index("orders_user_prefix_idx", &["user_code"], false);
        if let crate::model::IndexKey::Column(column) = &mut prefix.key_parts[0] {
            column.prefix_length = Some(4);
        }
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_code", "VARCHAR(32)", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_code"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![prefix],
        );
        let before = Schema {
            tables: vec![users.clone(), orders_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users, orders_after],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::FkWithoutIndex),
            "a prefix index must not count as FK index coverage"
        );
    }

    #[test]
    fn add_index_on_large_table_caution_under_postgres() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("user_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("user_id", "BIGINT", false, false),
                ],
                vec![],
                vec![index("orders_user_id_idx", &["user_id"], false)],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddIndexOnLargeTable)
            .expect("expected AddIndexOnLargeTable finding");
        assert_eq!(f.severity, ReviewSeverity::Caution);
        assert_eq!(f.table_name.as_deref(), Some("orders"));
        assert_eq!(f.column_name.as_deref(), Some("user_id"));
        assert!(f.message.contains("CREATE INDEX"));
    }

    #[test]
    fn add_index_on_large_table_does_not_fire_for_new_table() {
        let before = Schema::default();
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("user_id", "BIGINT", false, false),
                ],
                vec![],
                vec![index("orders_user_id_idx", &["user_id"], false)],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddIndexOnLargeTable)
        );
    }

    #[test]
    fn add_index_on_large_table_skipped_under_auto_dialect() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("user_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("user_id", "BIGINT", false, false),
                ],
                vec![],
                vec![index("orders_user_id_idx", &["user_id"], false)],
            )],
            ..Default::default()
        };
        let findings = run_all(&before, &after);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddIndexOnLargeTable),
            "Auto dialect must not fire lock-risk rules; got {findings:?}"
        );
    }

    #[test]
    fn add_fk_on_existing_caution_under_postgres() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![],
            vec![],
        );
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users.clone(), orders_before],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![users, orders_after],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddFkOnExisting)
            .expect("expected AddFkOnExisting finding");
        assert_eq!(f.severity, ReviewSeverity::Caution);
        assert_eq!(f.fk_name.as_deref(), Some("orders_user_fkey"));
        assert_eq!(f.related_table_id.as_deref(), Some("users"));
    }

    #[test]
    fn add_fk_on_existing_skipped_when_referencing_table_is_new() {
        let users = table(
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let before = Schema {
            tables: vec![users.clone()],
            ..Default::default()
        };
        let orders_after = table(
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let after = Schema {
            tables: vec![users, orders_after],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddFkOnExisting),
            "FK on a brand-new table is creation cost, not lock risk; got {findings:?}"
        );
    }

    #[test]
    fn add_fk_on_existing_resolves_unqualified_target_in_owner_schema() {
        // before:  auth.users exists; public.orders has no FK.
        // after:   auth.users + public.users (new) + public.orders with
        //          FK REFERENCES users (unqualified).
        // The unqualified `users` should resolve to `public.users` (the
        // owner's schema), which is freshly added in this migration. The
        // rule must NOT fire because the target is new.
        let auth_users = table_in(
            "auth",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![],
            vec![],
        );
        let before = Schema {
            tables: vec![auth_users.clone(), orders_before],
            ..Default::default()
        };
        let public_users = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let after = Schema {
            tables: vec![auth_users, public_users, orders_after],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AddFkOnExisting),
            "Unqualified `users` from public.orders must resolve to public.users (new) and skip the rule; got {findings:?}"
        );
        // The cascade-delete / drop-column-referenced rules should also
        // not see auth.users as the related target.
        for f in &findings {
            if let Some(rel) = f.related_table_id.as_deref() {
                assert_ne!(
                    rel, "auth.users",
                    "unqualified FK target must not resolve cross-schema to auth.users; got {f:?}"
                );
            }
        }
    }

    #[test]
    fn drop_table_referenced_silenced_when_all_same_shape_fks_dropped() {
        // before: public.orders has TWO FKs with identical shape
        //         (user_id -> public.users.id), differing only by name.
        // after:  both FKs are dropped, and public.users itself is dropped.
        // No FK survives that references public.users — drop-table-referenced
        // must NOT fire (the survival check accounts for the multiset of
        // same-shape FKs and recognizes both were dropped).
        let users = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let mut fk_a = fk(
            "orders_user_a_fkey",
            &["user_id"],
            "users",
            &["id"],
            ReferentialAction::NoAction,
        );
        fk_a.to_schema = Some("public".into());
        let mut fk_b = fk(
            "orders_user_b_fkey",
            &["user_id"],
            "users",
            &["id"],
            ReferentialAction::NoAction,
        );
        fk_b.to_schema = Some("public".into());
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk_a, fk_b],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders_before],
            ..Default::default()
        };
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![],
            vec![],
        );
        let after = Schema {
            tables: vec![orders_after],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropTableReferenced),
            "All same-shape FKs were dropped; drop-table-referenced should not fire, got: {findings:?}"
        );
    }

    /// Builds a migration that drops `public.users.email` while
    /// `public.orders` goes from two same-shape FKs on that column
    /// (differing only by name) to the first `kept_fks` of them.
    fn drop_email_with_same_shape_fks(kept_fks: usize) -> (Schema, Schema) {
        let users = |columns| table_in("public", "users", columns, vec![], vec![]);
        let fks: Vec<_> = ["orders_email_a_fkey", "orders_email_b_fkey"]
            .into_iter()
            .map(|name| {
                let mut fk = fk(
                    name,
                    &["user_email"],
                    "users",
                    &["email"],
                    ReferentialAction::NoAction,
                );
                fk.to_schema = Some("public".into());
                fk
            })
            .collect();
        let orders = |fks| {
            table_in(
                "public",
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("user_email", "TEXT", true, false),
                ],
                fks,
                vec![],
            )
        };
        let before = Schema {
            tables: vec![
                users(vec![
                    col("id", "BIGINT", false, true),
                    col("email", "TEXT", true, false),
                ]),
                orders(fks.clone()),
            ],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![
                users(vec![col("id", "BIGINT", false, true)]),
                orders(fks[..kept_fks].to_vec()),
            ],
            ..Default::default()
        };
        (before, after)
    }

    #[test]
    fn drop_column_referenced_silenced_when_all_same_shape_fks_dropped() {
        let (before, after) = drop_email_with_same_shape_fks(0);

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumn),
            "the column drop itself must still be reported, got: {findings:?}"
        );
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::DropColumnReferenced),
            "All same-shape FKs were dropped; drop-column-referenced should not fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_breaking_when_only_one_of_same_shape_fks_dropped() {
        let (before, after) = drop_email_with_same_shape_fks(1);

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "One same-shape FK still references users.email; drop-column-referenced must fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_table_referenced_breaking_when_only_one_of_same_shape_fks_dropped() {
        // before: public.orders has TWO FKs with identical shape
        //         (user_id -> public.users.id) named A and B.
        // after:  FK A is dropped; FK B survives. public.users is dropped.
        // The reference still exists (FK B), so drop-table-referenced must
        // fire — and the survival check must not over-suppress just because
        // *one* FK with that shape exists in after.
        let users = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let mut fk_a = fk(
            "orders_user_a_fkey",
            &["user_id"],
            "users",
            &["id"],
            ReferentialAction::NoAction,
        );
        fk_a.to_schema = Some("public".into());
        let mut fk_b = fk(
            "orders_user_b_fkey",
            &["user_id"],
            "users",
            &["id"],
            ReferentialAction::NoAction,
        );
        fk_b.to_schema = Some("public".into());
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk_a, fk_b.clone()],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders_before],
            ..Default::default()
        };
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk_b],
            vec![],
        );
        let after = Schema {
            tables: vec![orders_after],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropTableReferenced),
            "Surviving FK B still references public.users; drop-table-referenced must fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_breaking_when_modified_fk_qualifies_fallback_target() {
        // before: auth.users (id, email) + public.orders with FK
        //         REFERENCES users(email) — bare name, resolves to
        //         auth.users via search-path fallback (no public.users).
        // after:  auth.users (id) — email dropped.
        //         public.orders with same FK, now spelled
        //         REFERENCES auth.users(email).
        // The FK Modified: schema went None -> "auth", but the resolved
        // target is the same auth.users in both states. Shape is
        // semantically unchanged, so the FK must NOT be in removed_fks
        // and drop-column-referenced must still fire on the dropped
        // auth.users.email.
        let auth_users = table_in(
            "auth",
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let bare_fk = fk(
            "orders_user_email_fkey",
            &["user_email"],
            "users",
            &["email"],
            ReferentialAction::NoAction,
        );
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![bare_fk],
            vec![],
        );
        let before = Schema {
            tables: vec![auth_users, orders_before],
            ..Default::default()
        };
        let auth_users_after = table_in(
            "auth",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let mut qualified_fk = fk(
            "orders_user_email_fkey",
            &["user_email"],
            "users",
            &["email"],
            ReferentialAction::NoAction,
        );
        qualified_fk.to_schema = Some("auth".into());
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![qualified_fk],
            vec![],
        );
        let after = Schema {
            tables: vec![auth_users_after, orders_after],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "FK semantically unchanged after qualifying the fallback target; drop-column-referenced must still fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_breaking_when_fk_renamed_with_same_shape() {
        // public.orders has FK orders_user_email_fkey REFERENCES
        // public.users(email). The migration renames the constraint
        // (Removed orders_user_email_fkey + Added orders_users_email_fk)
        // and drops public.users.email. The reference still exists in
        // after, so drop-column-referenced must still fire.
        let users = table_in(
            "public",
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let mut old_named_fk = fk(
            "orders_user_email_fkey",
            &["user_email"],
            "users",
            &["email"],
            ReferentialAction::NoAction,
        );
        old_named_fk.to_schema = Some("public".into());
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![old_named_fk],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders_before],
            ..Default::default()
        };
        let users_after = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let mut renamed_fk = fk(
            "orders_users_email_fk",
            &["user_email"],
            "users",
            &["email"],
            ReferentialAction::NoAction,
        );
        renamed_fk.to_schema = Some("public".into());
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![renamed_fk],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders_after],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "FK was only renamed; the reference survives in after, drop-column-referenced must fire, got: {findings:?}"
        );
    }

    #[test]
    fn add_fk_on_existing_fires_for_search_path_fallback_target() {
        // before: auth.users + public.orders (no FK to users).
        // after:  auth.users + public.orders with new FK REFERENCES users.
        // No `public.users` exists in either side, so the unqualified FK
        // resolves to `auth.users` via bare-name uniqueness fallback (the
        // search-path-style behavior). Because that target existed in
        // `before`, `add-fk-on-existing` must fire.
        let auth_users = table_in(
            "auth",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![],
            vec![],
        );
        let before = Schema {
            tables: vec![auth_users.clone(), orders_before],
            ..Default::default()
        };
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
            ],
            vec![fk(
                "orders_user_fkey",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let after = Schema {
            tables: vec![auth_users, orders_after],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::AddFkOnExisting),
            "FK targets the only `users` (auth.users) which existed in before; rule must fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_not_silenced_when_other_homonym_fk_dropped() {
        // public.orders has two FKs referencing homonym tables:
        //   - orders_auth_user_fkey  (user_id)   -> auth.users(id)
        //   - orders_pub_user_fkey   (user_email)-> public.users(email)
        // The first is dropped; the second stays.
        // public.users.email is dropped at the same time.
        // The dropped FK targets auth.users; the remaining FK targets
        // public.users. drop-column-referenced for public.users.email
        // must still fire — the schema-aware RemovedFk key prevents the
        // dropped auth.users FK from masking the surviving public.users FK.
        let auth_users = table_in(
            "auth",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let public_users = table_in(
            "public",
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let mut auth_fk = fk(
            "orders_auth_user_fkey",
            &["user_id"],
            "users",
            &["id"],
            ReferentialAction::NoAction,
        );
        auth_fk.to_schema = Some("auth".into());
        let mut pub_fk = fk(
            "orders_pub_user_fkey",
            &["user_email"],
            "users",
            &["email"],
            ReferentialAction::NoAction,
        );
        pub_fk.to_schema = Some("public".into());
        let orders_before = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
                col("user_email", "TEXT", true, false),
            ],
            vec![auth_fk, pub_fk.clone()],
            vec![],
        );
        let before = Schema {
            tables: vec![auth_users.clone(), public_users, orders_before],
            ..Default::default()
        };
        let public_users_after = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_id", "BIGINT", false, false),
                col("user_email", "TEXT", true, false),
            ],
            vec![pub_fk],
            vec![],
        );
        let after = Schema {
            tables: vec![auth_users, public_users_after, orders_after],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "Surviving FK to public.users.email must still trigger drop-column-referenced; got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_breaking_when_modified_fk_only_qualifies_target() {
        // Modified FK where to_schema flips None -> Some(owner_schema)
        // but target table and column pairs are unchanged. The "shape"
        // is semantically identical, so the FK still references the
        // dropped column and drop-column-referenced must fire.
        let users = table_in(
            "public",
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let orders = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![users, orders],
            ..Default::default()
        };
        let users_after = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let mut qualified_fk = fk(
            "orders_user_email_fkey",
            &["user_email"],
            "users",
            &["email"],
            ReferentialAction::NoAction,
        );
        qualified_fk.to_schema = Some("public".into());
        let orders_after = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![qualified_fk],
            vec![],
        );
        let after = Schema {
            tables: vec![users_after, orders_after],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "Bare->qualified-but-equivalent FK is not a true retarget; drop-column-referenced must still fire, got: {findings:?}"
        );
    }

    #[test]
    fn drop_column_referenced_detects_homonym_target_in_owner_schema() {
        // before: auth.users (id) + public.users (id, email) + public.orders
        //         with FK REFERENCES users(email) — unqualified, owner is
        //         public, so the FK targets public.users.
        // after:  public.users.email is dropped; FK is unchanged.
        // Expectation: drop-column-referenced fires Breaking. The
        // pre-fix bare-name uniqueness check would silence this because
        // `same_name_tables == 2` (auth.users + public.users).
        let auth_users = table_in(
            "auth",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let public_users = table_in(
            "public",
            "users",
            vec![
                col("id", "BIGINT", false, true),
                col("email", "TEXT", true, false),
            ],
            vec![],
            vec![],
        );
        let public_orders = table_in(
            "public",
            "orders",
            vec![
                col("id", "BIGINT", false, true),
                col("user_email", "TEXT", true, false),
            ],
            vec![fk(
                "orders_user_email_fkey",
                &["user_email"],
                "users",
                &["email"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = Schema {
            tables: vec![auth_users.clone(), public_users, public_orders.clone()],
            ..Default::default()
        };
        let public_users_after = table_in(
            "public",
            "users",
            vec![col("id", "BIGINT", false, true)],
            vec![],
            vec![],
        );
        let after = Schema {
            tables: vec![auth_users, public_users_after, public_orders],
            ..Default::default()
        };

        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_id == ReviewRuleId::DropColumnReferenced),
            "FK from public.orders should resolve to public.users via owner schema; drop-column-referenced must fire, got: {findings:?}"
        );
    }

    #[test]
    fn alter_column_type_caution_under_postgres() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("external_id", "VARCHAR(64)", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("external_id", "UUID", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AlterColumnType)
            .expect("expected AlterColumnType finding");
        assert_eq!(f.severity, ReviewSeverity::Caution);
        assert_eq!(f.column_name.as_deref(), Some("external_id"));
    }

    #[test]
    fn alter_column_type_does_not_fire_for_nullability_only_change() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("nickname", "VARCHAR(255)", true, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("nickname", "VARCHAR(255)", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::AlterColumnType),
            "Same-type nullability flip should not raise alter-column-type lock risk; got {findings:?}"
        );
    }

    #[test]
    fn rewrite_table_pk_rotation_caution_under_mysql() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("public_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, false),
                    col("public_id", "BIGINT", false, true),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Mysql);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::RewriteTable)
            .expect("expected RewriteTable finding for PK rotation");
        assert_eq!(f.severity, ReviewSeverity::Caution);
        assert!(f.message.contains("Primary key on orders is being rotated"));
        assert!(f.message.contains("(id,public_id)"));
    }

    #[test]
    fn rewrite_table_column_drop_caution_under_mysql() {
        let before = Schema {
            tables: vec![table(
                "users",
                vec![
                    col("id", "BIGINT", false, true),
                    col("legacy_handle", "VARCHAR(64)", true, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "users",
                vec![col("id", "BIGINT", false, true)],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Mysql);
        let f = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::RewriteTable)
            .expect("expected RewriteTable finding for column drop");
        assert_eq!(f.severity, ReviewSeverity::Caution);
        assert_eq!(f.column_name.as_deref(), Some("legacy_handle"));
    }

    #[test]
    fn rewrite_table_skipped_under_postgres() {
        let before = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, true),
                    col("public_id", "BIGINT", false, false),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let after = Schema {
            tables: vec![table(
                "orders",
                vec![
                    col("id", "BIGINT", false, false),
                    col("public_id", "BIGINT", false, true),
                ],
                vec![],
                vec![],
            )],
            ..Default::default()
        };
        let findings = run_with_dialect(&before, &after, EffectiveDialect::Postgres);
        assert!(
            findings
                .iter()
                .all(|f| f.rule_id != ReviewRuleId::RewriteTable),
            "rewrite-table is MySQL-only; got {findings:?}"
        );
    }

    #[test]
    fn renamed_table_is_paired_by_stable_id() {
        // Schema JSON keeps the id while the display name changes; the rules
        // must still find the `before` side and see the dropped columns.
        let users = table(
            "users",
            vec![
                col("id", "int", false, true),
                col("email", "text", true, false),
            ],
            vec![],
            vec![],
        );
        let orders = table(
            "orders",
            vec![
                col("id", "int", false, true),
                col("user_id", "int", false, false),
            ],
            vec![fk(
                "fk_user",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = schema(vec![users.clone(), orders.clone()]);

        let mut accounts = users;
        accounts.name = "accounts".into();
        accounts.columns.retain(|c| c.name != "email");
        accounts.columns.push(col("tenant_id", "int", false, false));
        let after = schema(vec![accounts, orders]);

        let findings = run_all(&before, &after);
        assert_eq!(rule_count(&findings, ReviewRuleId::DropColumn), 1);
        assert_eq!(rule_count(&findings, ReviewRuleId::AddNotNullOnExisting), 1);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropColumn)
            .unwrap();
        assert_eq!(drop.table_id.as_deref(), Some("users"));
        assert_eq!(drop.table_name.as_deref(), Some("accounts"));
    }

    #[test]
    fn dropping_pk_referenced_by_self_fk_is_breaking() {
        let nodes = table(
            "nodes",
            vec![
                col("id", "int", false, true),
                col("parent_id", "int", true, false),
            ],
            vec![fk(
                "fk_parent",
                &["parent_id"],
                "nodes",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![],
        );
        let before = schema(vec![nodes.clone()]);
        let mut after_nodes = nodes;
        after_nodes.columns[0].is_primary_key = false;
        let after = schema(vec![after_nodes]);

        let findings = run_all(&before, &after);
        let drop = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::DropPkOrUnique)
            .expect("PK drop must be reported");
        assert_eq!(drop.severity, ReviewSeverity::Breaking);
        assert_eq!(drop.fk_name.as_deref(), Some("fk_parent"));
    }

    #[test]
    fn not_null_column_filled_by_the_database_is_not_reported() {
        let base = table("users", vec![col("id", "int", false, true)], vec![], vec![]);
        let before = schema(vec![base.clone()]);
        let with_column = |column: Column| {
            let mut after = base.clone();
            after.columns.push(column);
            schema(vec![after])
        };

        let mut defaulted = col("status", "text", false, false);
        defaulted.semantics.default_expression = Some("'active'".into());
        let mut identity = col("seq", "bigint", false, false);
        identity.semantics.identity = Some(crate::model::IdentitySpec { always: true });
        let mut generated = col("upper_id", "int", false, false);
        generated.semantics.generated = Some(crate::model::GeneratedColumn {
            expression: "id * 2".into(),
            stored: true,
        });
        let mut auto_increment = col("n", "int", false, false);
        auto_increment.semantics.auto_increment = true;
        let serial = col("s", "BIGSERIAL", false, false);
        for column in [defaulted, identity, generated, auto_increment, serial] {
            let name = column.name.clone();
            let findings = run_all(&before, &with_column(column));
            assert_eq!(
                rule_count(&findings, ReviewRuleId::AddNotNullOnExisting),
                0,
                "{name} is filled for existing rows"
            );
        }

        let mut null_default = col("note", "text", false, false);
        null_default.semantics.default_expression = Some("NULL::text".into());
        let findings = run_all(&before, &with_column(null_default));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddNotNullOnExisting), 1);
    }

    #[test]
    fn set_not_null_is_reported_even_with_a_default() {
        let mut column = col("status", "text", true, false);
        column.semantics.default_expression = Some("'active'".into());
        let before = schema(vec![table("users", vec![column.clone()], vec![], vec![])]);
        column.nullable = false;
        let after = schema(vec![table("users", vec![column], vec![], vec![])]);

        let findings = run_all(&before, &after);
        assert_eq!(rule_count(&findings, ReviewRuleId::AddNotNullOnExisting), 1);
    }

    fn check(name: Option<&str>, expression: &str) -> crate::model::CheckConstraint {
        crate::model::CheckConstraint {
            name: name.map(Into::into),
            expression: expression.into(),
        }
    }

    #[test]
    fn check_added_to_existing_table_is_reported() {
        let base = table(
            "items",
            vec![
                col("id", "int", false, true),
                col("qty", "int", true, false),
            ],
            vec![],
            vec![],
        );
        let before = schema(vec![base.clone()]);

        let mut table_check = base.clone();
        table_check.check_constraints = vec![check(Some("qty_positive"), "qty > 0")];
        let findings = run_all(&before, &schema(vec![table_check.clone()]));
        let added: Vec<_> = findings
            .iter()
            .filter(|f| f.rule_id == ReviewRuleId::AddCheckOnExisting)
            .collect();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].severity, ReviewSeverity::Warning);
        assert!(added[0].message.contains("CHECK qty_positive (qty > 0)"));

        // Changing the expression re-validates every row.
        let mut changed = table_check.clone();
        changed.check_constraints[0].expression = "qty >= 10".into();
        let findings = run_all(&schema(vec![table_check]), &schema(vec![changed]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddCheckOnExisting), 1);

        // Column-level CHECK on an existing column.
        let mut column_check = base.clone();
        column_check.columns[1]
            .semantics
            .check_constraints
            .push(check(None, "qty < 100"));
        let findings = run_all(&before, &schema(vec![column_check]));
        let finding = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddCheckOnExisting)
            .expect("column CHECK must be reported");
        assert_eq!(finding.column_name.as_deref(), Some("qty"));

        // A new column with a CHECK holds no data yet.
        let mut new_column = base;
        let mut flag = col("flag", "int", true, false);
        flag.semantics
            .check_constraints
            .push(check(None, "flag IN (0, 1)"));
        new_column.columns.push(flag);
        let findings = run_all(&before, &schema(vec![new_column]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddCheckOnExisting), 0);
    }

    #[test]
    fn check_matching_its_generated_name_is_not_reported() {
        let mut unnamed = table(
            "items",
            vec![col("qty", "int", true, false)],
            vec![],
            vec![],
        );
        unnamed.check_constraints = vec![check(None, "qty > 0")];
        let mut named = unnamed.clone();
        named.check_constraints = vec![check(Some("items_qty_check"), "QTY > 0")];

        let findings = run_all(&schema(vec![unnamed]), &schema(vec![named]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddCheckOnExisting), 0);
    }

    #[test]
    fn primary_key_on_existing_columns_is_reported_unless_already_unique() {
        let base = table(
            "users",
            vec![
                col("email", "text", false, false),
                col("name", "text", true, false),
            ],
            vec![],
            vec![],
        );
        let before = schema(vec![base.clone()]);

        let mut promoted = base.clone();
        promoted.columns[0].is_primary_key = true;
        let findings = run_all(&before, &schema(vec![promoted.clone()]));
        let finding = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddUniqueOnExisting)
            .expect("PK on existing column must be reported");
        assert_eq!(finding.column_name.as_deref(), Some("email"));

        // Already guaranteed unique by a UNIQUE index.
        let mut unique_before = base.clone();
        unique_before.indexes = vec![index("users_email_key", &["email"], true)];
        let mut unique_after = promoted;
        unique_after.indexes = unique_before.indexes.clone();
        let findings = run_all(&schema(vec![unique_before]), &schema(vec![unique_after]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddUniqueOnExisting), 0);

        // A new surrogate key column is numbered by the database.
        let mut surrogate = base.clone();
        surrogate.columns.push(col("id", "BIGSERIAL", false, true));
        let findings = run_all(&before, &schema(vec![surrogate]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddUniqueOnExisting), 0);

        // A new constant-default column adds no uniqueness to (email).
        let mut constant = base;
        constant.columns[0].is_primary_key = true;
        let mut tenant = col("tenant_id", "int", false, true);
        tenant.semantics.default_expression = Some("1".into());
        constant.columns.push(tenant);
        let findings = run_all(&before, &schema(vec![constant]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddUniqueOnExisting), 1);
    }

    #[test]
    fn widening_a_primary_key_is_not_reported_as_new_uniqueness() {
        let before_table = table(
            "memberships",
            vec![
                col("user_id", "int", false, true),
                col("org_id", "int", false, false),
            ],
            vec![],
            vec![],
        );
        let mut after_table = before_table.clone();
        after_table.columns[1].is_primary_key = true;
        let findings = run_all(&schema(vec![before_table]), &schema(vec![after_table]));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddUniqueOnExisting), 0);
    }

    #[test]
    fn changed_index_is_a_rebuild_on_an_existing_table() {
        let mut before_table = table(
            "users",
            vec![
                col("id", "int", false, true),
                col("email", "text", true, false),
            ],
            vec![],
            vec![index("idx_users_email", &["email"], false)],
        );
        before_table
            .columns
            .push(col("tenant_id", "int", true, false));
        let mut after_table = before_table.clone();
        after_table.indexes = vec![index("idx_users_email", &["tenant_id", "email"], false)];

        let findings = run_with_dialect(
            &schema(vec![before_table]),
            &schema(vec![after_table]),
            EffectiveDialect::Postgres,
        );
        let finding = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::AddIndexOnLargeTable)
            .expect("changed index must be reported");
        assert!(finding.message.starts_with("Changed index idx_users_email"));
    }

    #[test]
    fn changed_fk_is_revalidated_and_checked_for_an_index() {
        let users = table("users", vec![col("id", "int", false, true)], vec![], vec![]);
        let orders = table(
            "orders",
            vec![
                col("id", "int", false, true),
                col("user_id", "int", true, false),
                col("buyer_id", "int", true, false),
            ],
            vec![fk(
                "fk_user",
                &["user_id"],
                "users",
                &["id"],
                ReferentialAction::NoAction,
            )],
            vec![index("idx_orders_user_id", &["user_id"], false)],
        );
        let before = schema(vec![users.clone(), orders.clone()]);

        // Moved onto an unindexed column.
        let mut moved = orders.clone();
        moved.foreign_keys[0].from_columns = vec!["buyer_id".into()];
        let findings = run_with_dialect(
            &before,
            &schema(vec![users.clone(), moved]),
            EffectiveDialect::Postgres,
        );
        let missing_index = findings
            .iter()
            .find(|f| f.rule_id == ReviewRuleId::FkWithoutIndex)
            .expect("moved FK without index must be reported");
        assert!(missing_index.message.starts_with("Changed FK fk_user"));
        assert_eq!(rule_count(&findings, ReviewRuleId::AddFkOnExisting), 1);

        // Only the referential action changes: re-created, same columns.
        let mut action_only = orders;
        action_only.foreign_keys[0].on_delete = ReferentialAction::Restrict;
        let findings = run_with_dialect(
            &before,
            &schema(vec![users, action_only]),
            EffectiveDialect::Postgres,
        );
        assert_eq!(rule_count(&findings, ReviewRuleId::AddFkOnExisting), 1);
        assert_eq!(rule_count(&findings, ReviewRuleId::FkWithoutIndex), 0);
    }
}
