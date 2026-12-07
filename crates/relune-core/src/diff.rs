//! Schema diff engine for comparing database schemas.
//!
//! This module provides functionality to compare two schemas and identify
//! the differences between them, including added, removed, and modified
//! tables, views, enums, columns, and constraints.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::export::{ColumnExport, ForeignKeyExport, IndexExport, export_fk};
use crate::model::{Column, Enum, ForeignKey, Schema, Table, View};

mod default_schema;

pub use default_schema::{align_default_schema, default_schema_name};

/// Case-insensitive fingerprint of an index's non-key-part attributes:
/// uniqueness, partial predicate, `INCLUDE` columns, and access method. Key
/// parts are compared separately (see `key_parts_differ`) so that per-column
/// sort/nulls/prefix detail can be matched with "unspecified matches anything"
/// semantics.
type IndexScalarSignature = (bool, Option<String>, Vec<String>, Option<String>);

/// The effective sort order of a key part: an unspecified order defaults to
/// `ASC` (the SQL default), so an implicit and an explicit `ASC` compare equal.
/// Introspection populates the order explicitly, so an unspecified value only
/// arises from parsed SQL that omitted it.
fn effective_sort_order(order: Option<crate::model::SortOrder>) -> crate::model::SortOrder {
    order.unwrap_or(crate::model::SortOrder::Asc)
}

/// The effective nulls ordering of a key part: an unspecified value defaults to
/// the SQL default for the effective sort order (`NULLS LAST` for `ASC`,
/// `NULLS FIRST` for `DESC`), so an implicit and an explicit default compare
/// equal.
fn effective_nulls_order(
    order: Option<crate::model::SortOrder>,
    nulls: Option<crate::model::NullsOrder>,
) -> crate::model::NullsOrder {
    use crate::model::{NullsOrder, SortOrder};

    nulls.unwrap_or_else(|| match effective_sort_order(order) {
        SortOrder::Asc => NullsOrder::Last,
        SortOrder::Desc => NullsOrder::First,
    })
}

/// Normalizes SQL text for comparison: trims it and lowercases everything
/// outside quoted literals (`'...'`, `$$...$$`, `$tag$...$tag$`) and quoted
/// identifiers (`"..."`), so keyword and unquoted identifier case is ignored
/// while a change inside `'Active'` or `"Name"` is still detected.
pub(crate) fn normalize_sql_case(text: &str) -> String {
    let text = text.trim();
    let mut normalized = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        let quoted_len = match ch {
            // A doubled quote (`''`) reads as two adjacent quoted runs, which
            // keeps the escaped quote verbatim as well.
            '\'' | '"' => Some(rest[1..].find(ch).map_or(rest.len(), |end| end + 2)),
            '$' => dollar_quote_tag(rest).map(|tag| {
                rest[tag.len()..]
                    .find(tag)
                    .map_or(rest.len(), |end| end + 2 * tag.len())
            }),
            _ => None,
        }
        .unwrap_or(0);
        if quoted_len > 0 {
            normalized.push_str(&rest[..quoted_len]);
            rest = &rest[quoted_len..];
        } else {
            normalized.extend(ch.to_lowercase());
            rest = &rest[ch.len_utf8()..];
        }
    }
    normalized
}

/// Returns the opening tag (`$$` or `$name$`) when `text` starts a
/// `PostgreSQL` dollar-quoted literal. A positional parameter such as `$1`
/// is not a tag.
fn dollar_quote_tag(text: &str) -> Option<&str> {
    let body = text.strip_prefix('$')?;
    let end = body.find('$')?;
    let name = &body[..end];
    let valid = name
        .chars()
        .enumerate()
        .all(|(index, ch)| ch == '_' || ch.is_alphabetic() || (index > 0 && ch.is_ascii_digit()));
    valid.then(|| &text[..end + 2])
}

/// Items of one kind (foreign keys, indexes, checks) matched between two
/// tables.
struct MatchedItems<'a, T> {
    removed: Vec<&'a T>,
    added: Vec<&'a T>,
    paired: Vec<(&'a T, &'a T)>,
}

/// How `match_items` identifies an old and a new item as the same object.
#[derive(Clone, Copy)]
enum MatchBy {
    /// Equal keys: the same name, or the same shape for unnamed items.
    Key,
    /// Equal keys where the old item is named.
    Name,
    /// Equal shapes where at least one side is unnamed.
    Shape,
}

/// Matches `old` and `new` items by `key`, and by `shape` when at least one
/// side is unnamed.
///
/// Matching by shape lets an unnamed constraint written in DDL match the same
/// constraint under the name the database generated for it (e.g.
/// `orders_user_id_fkey`), instead of reporting a drop and a re-create. Two
/// named items are never paired by shape, so a rename stays visible.
///
/// Several items can share a key or shape, such as an unnamed `UNIQUE (email)`
/// and an unnamed plain index on `(email)`, so pairs are committed in passes:
/// unchanged items by key (`differs` is false), changed named items by name,
/// unchanged items by shape, and finally changed items by shape. A changed
/// item therefore never takes the unchanged counterpart of another item, and
/// a surplus is reported as removed or added rather than dropped. Items are
/// visited in key order (input order within a key), so the output is
/// deterministic.
fn match_items<'a, T, K: Ord>(
    old: &'a [T],
    new: &'a [T],
    key: impl Fn(&'a T) -> K,
    shape: impl Fn(&'a T) -> K,
    is_named: impl Fn(&T) -> bool,
    differs: impl Fn(&T, &T) -> bool,
) -> MatchedItems<'a, T> {
    let keyed = |items: &'a [T]| {
        let mut keyed: Vec<(K, &'a T)> = items.iter().map(|item| (key(item), item)).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        keyed
    };
    let mut removed = keyed(old);
    let mut added = keyed(new);
    let mut paired = Vec::new();

    for (match_by, unchanged_only) in [
        (MatchBy::Key, true),
        (MatchBy::Name, false),
        (MatchBy::Shape, true),
        (MatchBy::Shape, false),
    ] {
        removed.retain(|(old_key, old_item)| {
            let Some(position) = added.iter().position(|(new_key, new_item)| {
                let same = match match_by {
                    MatchBy::Key => new_key == old_key,
                    MatchBy::Name => is_named(old_item) && new_key == old_key,
                    MatchBy::Shape => {
                        (!is_named(old_item) || !is_named(new_item))
                            && shape(new_item) == shape(old_item)
                    }
                };
                same && (!unchanged_only || !differs(old_item, new_item))
            }) else {
                return true;
            };
            paired.push((*old_item, added.remove(position).1));
            false
        });
    }

    MatchedItems {
        removed: removed.into_iter().map(|(_, item)| item).collect(),
        added: added.into_iter().map(|(_, item)| item).collect(),
        paired,
    }
}

/// The kind of change detected in a diff.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// The item was added in the new schema.
    #[default]
    Added,
    /// The item was removed in the new schema.
    Removed,
    /// The item was modified between schemas.
    Modified,
}

impl std::fmt::Display for ChangeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Added => write!(f, "added"),
            Self::Removed => write!(f, "removed"),
            Self::Modified => write!(f, "modified"),
        }
    }
}

/// Summary statistics for a schema diff.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffSummary {
    /// Number of tables added.
    pub tables_added: usize,
    /// Number of tables removed.
    pub tables_removed: usize,
    /// Number of tables modified.
    pub tables_modified: usize,
    /// Total number of column changes.
    pub columns_changed: usize,
    /// Total number of foreign key changes.
    pub foreign_keys_changed: usize,
    /// Total number of index changes.
    pub indexes_changed: usize,
    /// Total number of table-level `CHECK` constraint changes.
    #[serde(default)]
    pub check_constraints_changed: usize,
    /// Number of views added.
    pub views_added: usize,
    /// Number of views removed.
    pub views_removed: usize,
    /// Number of views modified.
    pub views_modified: usize,
    /// Total number of view column changes.
    pub view_columns_changed: usize,
    /// Total number of view definition changes.
    pub view_definitions_changed: usize,
    /// Number of enums added.
    pub enums_added: usize,
    /// Number of enums removed.
    pub enums_removed: usize,
    /// Number of enums modified.
    pub enums_modified: usize,
    /// Total number of enum value changes.
    pub enum_values_changed: usize,
}

impl DiffSummary {
    /// Returns true if there are no changes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.tables_added == 0
            && self.tables_removed == 0
            && self.tables_modified == 0
            && self.columns_changed == 0
            && self.foreign_keys_changed == 0
            && self.indexes_changed == 0
            && self.check_constraints_changed == 0
            && self.views_added == 0
            && self.views_removed == 0
            && self.views_modified == 0
            && self.view_columns_changed == 0
            && self.view_definitions_changed == 0
            && self.enums_added == 0
            && self.enums_removed == 0
            && self.enums_modified == 0
            && self.enum_values_changed == 0
    }

    /// Returns the total number of changes.
    #[must_use]
    pub const fn total_changes(&self) -> usize {
        self.tables_added
            + self.tables_removed
            + self.tables_modified
            + self.columns_changed
            + self.foreign_keys_changed
            + self.indexes_changed
            + self.check_constraints_changed
            + self.views_added
            + self.views_removed
            + self.views_modified
            + self.view_columns_changed
            + self.view_definitions_changed
            + self.enums_added
            + self.enums_removed
            + self.enums_modified
            + self.enum_values_changed
    }

    /// Returns the number of added schema objects.
    #[must_use]
    pub const fn added_items(&self) -> usize {
        self.tables_added + self.views_added + self.enums_added
    }

    /// Returns the number of removed schema objects.
    #[must_use]
    pub const fn removed_items(&self) -> usize {
        self.tables_removed + self.views_removed + self.enums_removed
    }

    /// Returns the number of modified schema objects.
    #[must_use]
    pub const fn modified_items(&self) -> usize {
        self.tables_modified + self.views_modified + self.enums_modified
    }
}

/// Diff for a single column between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ColumnDiff {
    /// Column name.
    pub column_name: String,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Old value (present for Modified and Removed).
    pub old_value: Option<ColumnExport>,
    /// New value (present for Modified and Added).
    pub new_value: Option<ColumnExport>,
}

impl ColumnDiff {
    /// Creates a new column diff for an added column.
    #[must_use]
    pub fn added(column: &Column) -> Self {
        Self {
            column_name: column.name.clone(),
            change_kind: ChangeKind::Added,
            old_value: None,
            new_value: Some(Self::export_column(column)),
        }
    }

    /// Creates a new column diff for a removed column.
    #[must_use]
    pub fn removed(column: &Column) -> Self {
        Self {
            column_name: column.name.clone(),
            change_kind: ChangeKind::Removed,
            old_value: Some(Self::export_column(column)),
            new_value: None,
        }
    }

    /// Creates a new column diff for a modified column.
    #[must_use]
    pub fn modified(old_column: &Column, new_column: &Column) -> Self {
        Self {
            column_name: new_column.name.clone(),
            change_kind: ChangeKind::Modified,
            old_value: Some(Self::export_column(old_column)),
            new_value: Some(Self::export_column(new_column)),
        }
    }

    fn export_column(col: &Column) -> ColumnExport {
        ColumnExport {
            name: col.name.clone(),
            data_type: col.data_type.clone(),
            nullable: col.nullable,
            primary_key: col.is_primary_key,
            comment: col.comment.clone(),
            enum_values: col.enum_values.clone(),
            semantics: col.semantics.clone(),
        }
    }
}

fn diff_columns(old_columns: &[Column], new_columns: &[Column]) -> Vec<ColumnDiff> {
    diff_columns_with(old_columns, new_columns, columns_differ)
}

fn diff_columns_with(
    old_columns: &[Column],
    new_columns: &[Column],
    differs: impl Fn(&Column, &Column) -> bool,
) -> Vec<ColumnDiff> {
    let old_map: HashMap<String, &Column> = old_columns
        .iter()
        .map(|c| (c.name.to_lowercase(), c))
        .collect();
    let new_map: HashMap<String, &Column> = new_columns
        .iter()
        .map(|c| (c.name.to_lowercase(), c))
        .collect();

    let old_names: BTreeSet<&String> = old_map.keys().collect();
    let new_names: BTreeSet<&String> = new_map.keys().collect();

    let mut diffs = Vec::new();

    for name in old_names.difference(&new_names) {
        diffs.push(ColumnDiff::removed(old_map[name.as_str()]));
    }

    for name in new_names.difference(&old_names) {
        diffs.push(ColumnDiff::added(new_map[name.as_str()]));
    }

    for name in old_names.intersection(&new_names) {
        let old_col = old_map[name.as_str()];
        let new_col = new_map[name.as_str()];
        if differs(old_col, new_col) {
            diffs.push(ColumnDiff::modified(old_col, new_col));
        }
    }

    diffs
}

fn columns_differ(a: &Column, b: &Column) -> bool {
    a.data_type != b.data_type
        || a.nullable != b.nullable
        || a.is_primary_key != b.is_primary_key
        || a.enum_values != b.enum_values
        || a.semantics != b.semantics
}

fn view_columns_differ(a: &Column, b: &Column) -> bool {
    matches!(
        (known_view_data_type(a), known_view_data_type(b)),
        (Some(left), Some(right)) if left != right
    )
}

fn known_view_data_type(column: &Column) -> Option<&str> {
    let data_type = column.data_type.trim();
    if data_type.eq_ignore_ascii_case("unknown") || data_type.is_empty() {
        None
    } else {
        Some(data_type)
    }
}

/// Diff for a single foreign key between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForeignKeyDiff {
    /// Foreign key name (if named).
    pub name: Option<String>,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Old value (present for Modified and Removed).
    pub old_value: Option<ForeignKeyExport>,
    /// New value (present for Modified and Added).
    pub new_value: Option<ForeignKeyExport>,
}

impl ForeignKeyDiff {
    /// Creates a new foreign key diff for an added FK.
    #[must_use]
    pub fn added(fk: &ForeignKey) -> Self {
        Self {
            name: fk.name.clone(),
            change_kind: ChangeKind::Added,
            old_value: None,
            new_value: Some(export_fk(fk)),
        }
    }

    /// Creates a new foreign key diff for a removed FK.
    #[must_use]
    pub fn removed(fk: &ForeignKey) -> Self {
        Self {
            name: fk.name.clone(),
            change_kind: ChangeKind::Removed,
            old_value: Some(export_fk(fk)),
            new_value: None,
        }
    }

    /// Creates a new foreign key diff for a modified FK.
    #[must_use]
    pub fn modified(old_fk: &ForeignKey, new_fk: &ForeignKey) -> Self {
        Self {
            name: new_fk.name.clone(),
            change_kind: ChangeKind::Modified,
            old_value: Some(export_fk(old_fk)),
            new_value: Some(export_fk(new_fk)),
        }
    }
}

/// Diff for a single index between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexDiff {
    /// Index name (if named).
    pub name: Option<String>,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Old value (present for Modified and Removed).
    pub old_value: Option<IndexExport>,
    /// New value (present for Modified and Added).
    pub new_value: Option<IndexExport>,
}

impl IndexDiff {
    /// Creates a new index diff for an added index.
    #[must_use]
    pub fn added(index: &crate::model::Index) -> Self {
        Self {
            name: index.name.clone(),
            change_kind: ChangeKind::Added,
            old_value: None,
            new_value: Some(Self::export_index(index)),
        }
    }

    /// Creates a new index diff for a removed index.
    #[must_use]
    pub fn removed(index: &crate::model::Index) -> Self {
        Self {
            name: index.name.clone(),
            change_kind: ChangeKind::Removed,
            old_value: Some(Self::export_index(index)),
            new_value: None,
        }
    }

    /// Creates a new index diff for a modified index.
    #[must_use]
    pub fn modified(old_index: &crate::model::Index, new_index: &crate::model::Index) -> Self {
        Self {
            name: new_index.name.clone(),
            change_kind: ChangeKind::Modified,
            old_value: Some(Self::export_index(old_index)),
            new_value: Some(Self::export_index(new_index)),
        }
    }

    fn export_index(idx: &crate::model::Index) -> IndexExport {
        IndexExport::from_index(idx)
    }
}

/// Diff for a single table-level `CHECK` constraint between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckConstraintDiff {
    /// Constraint name, if named.
    pub name: Option<String>,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Old check expression (present for Modified and Removed).
    pub old_value: Option<String>,
    /// New check expression (present for Modified and Added).
    pub new_value: Option<String>,
}

/// Diff for a single table between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableDiff {
    /// Stable identifier of the table (matches `Table::stable_id`). Tables
    /// are paired across the two schemas by this id, so it also locates the
    /// `before` side of a table whose name changed.
    pub stable_id: String,
    /// Table name (qualified with schema if applicable).
    pub table_name: String,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Column diffs within this table.
    pub column_diffs: Vec<ColumnDiff>,
    /// Foreign key diffs within this table.
    pub fk_diffs: Vec<ForeignKeyDiff>,
    /// Index diffs within this table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub index_diffs: Vec<IndexDiff>,
    /// Table-level `CHECK` constraint diffs within this table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_diffs: Vec<CheckConstraintDiff>,
}

impl TableDiff {
    /// Creates a new table diff for an added table.
    #[must_use]
    pub fn added(table: &Table) -> Self {
        Self {
            stable_id: table.stable_id.clone(),
            table_name: table.qualified_name(),
            change_kind: ChangeKind::Added,
            column_diffs: table.columns.iter().map(ColumnDiff::added).collect(),
            fk_diffs: table
                .foreign_keys
                .iter()
                .map(ForeignKeyDiff::added)
                .collect(),
            index_diffs: table.indexes.iter().map(IndexDiff::added).collect(),
            check_diffs: table
                .check_constraints
                .iter()
                .map(|c| CheckConstraintDiff {
                    name: c.name.clone(),
                    change_kind: ChangeKind::Added,
                    old_value: None,
                    new_value: Some(c.expression.clone()),
                })
                .collect(),
        }
    }

    /// Creates a new table diff for a removed table.
    #[must_use]
    pub fn removed(table: &Table) -> Self {
        Self {
            stable_id: table.stable_id.clone(),
            table_name: table.qualified_name(),
            change_kind: ChangeKind::Removed,
            column_diffs: table.columns.iter().map(ColumnDiff::removed).collect(),
            fk_diffs: table
                .foreign_keys
                .iter()
                .map(ForeignKeyDiff::removed)
                .collect(),
            index_diffs: table.indexes.iter().map(IndexDiff::removed).collect(),
            check_diffs: table
                .check_constraints
                .iter()
                .map(|c| CheckConstraintDiff {
                    name: c.name.clone(),
                    change_kind: ChangeKind::Removed,
                    old_value: Some(c.expression.clone()),
                    new_value: None,
                })
                .collect(),
        }
    }

    /// Creates a new table diff for a modified table.
    #[must_use]
    pub fn modified(old_table: &Table, new_table: &Table) -> Self {
        let column_diffs = diff_columns(&old_table.columns, &new_table.columns);
        let fk_diffs = Self::diff_foreign_keys(&old_table.foreign_keys, &new_table.foreign_keys);
        let index_diffs = Self::diff_indexes(&old_table.indexes, &new_table.indexes);
        let check_diffs = Self::diff_check_constraints(
            &old_table.check_constraints,
            &new_table.check_constraints,
        );

        Self {
            stable_id: new_table.stable_id.clone(),
            table_name: new_table.qualified_name(),
            change_kind: ChangeKind::Modified,
            column_diffs,
            fk_diffs,
            index_diffs,
            check_diffs,
        }
    }

    fn diff_check_constraints(
        old_checks: &[crate::model::CheckConstraint],
        new_checks: &[crate::model::CheckConstraint],
    ) -> Vec<CheckConstraintDiff> {
        // Key by name when present; otherwise by the normalized expression so
        // that an unnamed check keeps its identity across before/after.
        fn key(check: &crate::model::CheckConstraint) -> String {
            match &check.name {
                Some(name) if !name.is_empty() => format!("n:{name}"),
                _ => shape(check),
            }
        }
        fn shape(check: &crate::model::CheckConstraint) -> String {
            format!("e:{}", normalize_sql_case(&check.expression))
        }

        let matched = match_items(
            old_checks,
            new_checks,
            key,
            shape,
            |check| check.name.as_ref().is_some_and(|name| !name.is_empty()),
            |old_c, new_c| {
                normalize_sql_case(&old_c.expression) != normalize_sql_case(&new_c.expression)
            },
        );

        let mut diffs: Vec<CheckConstraintDiff> = matched
            .removed
            .into_iter()
            .map(|c| CheckConstraintDiff {
                name: c.name.clone(),
                change_kind: ChangeKind::Removed,
                old_value: Some(c.expression.clone()),
                new_value: None,
            })
            .collect();
        diffs.extend(matched.added.into_iter().map(|c| CheckConstraintDiff {
            name: c.name.clone(),
            change_kind: ChangeKind::Added,
            old_value: None,
            new_value: Some(c.expression.clone()),
        }));
        diffs.extend(
            matched
                .paired
                .into_iter()
                .filter(|(old_c, new_c)| {
                    normalize_sql_case(&old_c.expression) != normalize_sql_case(&new_c.expression)
                })
                .map(|(old_c, new_c)| CheckConstraintDiff {
                    name: new_c.name.clone(),
                    change_kind: ChangeKind::Modified,
                    old_value: Some(old_c.expression.clone()),
                    new_value: Some(new_c.expression.clone()),
                }),
        );
        diffs
    }

    fn diff_foreign_keys(old_fks: &[ForeignKey], new_fks: &[ForeignKey]) -> Vec<ForeignKeyDiff> {
        let matched = match_items(
            old_fks,
            new_fks,
            Self::fk_key,
            Self::fk_shape_key,
            |fk| fk.name.is_some(),
            Self::fks_differ,
        );

        let mut diffs: Vec<ForeignKeyDiff> = matched
            .removed
            .into_iter()
            .map(ForeignKeyDiff::removed)
            .collect();
        diffs.extend(matched.added.into_iter().map(ForeignKeyDiff::added));
        diffs.extend(
            matched
                .paired
                .into_iter()
                .filter(|(old_fk, new_fk)| Self::fks_differ(old_fk, new_fk))
                .map(|(old_fk, new_fk)| ForeignKeyDiff::modified(old_fk, new_fk)),
        );
        diffs
    }

    fn fk_key(fk: &ForeignKey) -> String {
        fk.name.clone().unwrap_or_else(|| Self::fk_shape_key(fk))
    }

    /// Name-independent identity of an FK: its target and column pairs.
    fn fk_shape_key(fk: &ForeignKey) -> String {
        // Keep the key unambiguous without relying on separators. Lowercase
        // the target schema/table so case-only differences do not split one
        // logical FK into spurious add/remove pairs (column names are already
        // lowercased in `fk_column_pairs`).
        let to_schema = fk.to_schema.as_ref().map(|s| s.to_lowercase());
        let mut key = String::new();
        Self::push_key_option(&mut key, to_schema.as_deref());
        Self::push_key_part(&mut key, &fk.to_table.to_lowercase());
        Self::push_key_pairs(&mut key, &Self::fk_column_pairs(fk));
        key
    }

    fn push_key_option(key: &mut String, value: Option<&str>) {
        match value {
            Some(value) => {
                key.push('1');
                key.push(':');
                Self::push_key_part(key, value);
            }
            None => key.push_str("0;"),
        }
    }

    fn push_key_pairs(key: &mut String, pairs: &[(String, String)]) {
        key.push_str(&pairs.len().to_string());
        key.push('[');
        for (from_column, to_column) in pairs {
            Self::push_key_part(key, from_column);
            Self::push_key_part(key, to_column);
        }
        key.push(']');
    }

    fn push_key_part(key: &mut String, value: &str) {
        key.push_str(&value.len().to_string());
        key.push(':');
        key.push_str(value);
        key.push(';');
    }

    fn fks_differ(a: &ForeignKey, b: &ForeignKey) -> bool {
        // Compare the target schema/table case-insensitively, consistent with
        // `fk_key`/`fk_column_pairs`, so a case-only rename is not reported as a
        // modification.
        a.from_columns.len() != b.from_columns.len()
            || a.to_columns.len() != b.to_columns.len()
            || Self::fk_column_pairs(a) != Self::fk_column_pairs(b)
            || Self::lower_opt(a.to_schema.as_deref()) != Self::lower_opt(b.to_schema.as_deref())
            || a.to_table.to_lowercase() != b.to_table.to_lowercase()
            || a.on_delete != b.on_delete
            || a.on_update != b.on_update
    }

    fn lower_opt(value: Option<&str>) -> Option<String> {
        value.map(str::to_lowercase)
    }

    fn fk_column_pairs(fk: &ForeignKey) -> Vec<(String, String)> {
        // Normalize to lowercase so case-only differences in column names do not
        // produce spurious add/remove or modified diffs.
        let mut pairs: Vec<(String, String)> = fk
            .from_columns
            .iter()
            .map(|c| c.to_lowercase())
            .zip(fk.to_columns.iter().map(|c| c.to_lowercase()))
            .collect();
        pairs.sort_unstable();
        pairs
    }

    fn diff_indexes(
        old_indexes: &[crate::model::Index],
        new_indexes: &[crate::model::Index],
    ) -> Vec<IndexDiff> {
        let matched = match_items(
            old_indexes,
            new_indexes,
            Self::index_key,
            |idx| Cow::Owned(Self::index_shape_key(idx)),
            |idx| idx.name.as_ref().is_some_and(|name| !name.is_empty()),
            Self::indexes_differ,
        );

        let mut diffs: Vec<IndexDiff> = matched
            .removed
            .into_iter()
            .map(IndexDiff::removed)
            .collect();
        diffs.extend(matched.added.into_iter().map(IndexDiff::added));
        diffs.extend(
            matched
                .paired
                .into_iter()
                .filter(|(old_idx, new_idx)| Self::indexes_differ(old_idx, new_idx))
                .map(|(old_idx, new_idx)| IndexDiff::modified(old_idx, new_idx)),
        );
        diffs
    }

    fn index_key(idx: &crate::model::Index) -> Cow<'_, str> {
        match &idx.name {
            Some(name) if !name.is_empty() => Cow::Borrowed(name),
            _ => Cow::Owned(Self::index_shape_key(idx)),
        }
    }

    /// Name-independent identity of an index: its ordered key parts.
    ///
    /// Built unambiguously by length-prefixing each normalized key part. A
    /// naive `_`-join collides on boundary cases such as `["a_b", "c"]` vs
    /// `["a", "b_c"]`. Column and expression parts are tagged so a column
    /// named like an expression does not collide with a genuine expression
    /// part.
    fn index_shape_key(idx: &crate::model::Index) -> String {
        let mut key = String::from("idx_");
        for part in &idx.key_parts {
            let (tag, text) = match part {
                crate::model::IndexKey::Column(column) => ("c", column.name.to_lowercase()),
                crate::model::IndexKey::Expression(expr) => ("e", normalize_sql_case(expr)),
            };
            key.push_str(tag);
            Self::push_key_part(&mut key, &text);
        }
        key
    }

    fn indexes_differ(a: &crate::model::Index, b: &crate::model::Index) -> bool {
        Self::index_scalar_signature(a) != Self::index_scalar_signature(b)
            || Self::key_parts_differ(&a.key_parts, &b.key_parts)
    }

    fn index_scalar_signature(idx: &crate::model::Index) -> IndexScalarSignature {
        (
            idx.is_unique,
            idx.predicate.as_deref().map(normalize_sql_case),
            idx.included_columns
                .iter()
                .map(|c| c.to_lowercase())
                .collect(),
            idx.method.as_ref().map(|m| m.to_lowercase()),
        )
    }

    /// Compares ordered key parts for a real difference.
    ///
    /// Sort order and nulls ordering are compared by their *effective* value:
    /// an unspecified order defaults to `ASC`, and an unspecified nulls ordering
    /// to that order's SQL default, so an implicit `ASC` matches an explicit
    /// `ASC` while a real `ASC`/`DESC` flip is still reported. Prefix length is
    /// compared directly (`None` means the whole column). Introspection
    /// populates these explicitly, so the normalization only absorbs values
    /// omitted from parsed SQL rather than masking a real difference.
    fn key_parts_differ(a: &[crate::model::IndexKey], b: &[crate::model::IndexKey]) -> bool {
        use crate::model::IndexKey;

        if a.len() != b.len() {
            return true;
        }
        a.iter()
            .zip(b.iter())
            .any(|(left, right)| match (left, right) {
                (IndexKey::Column(x), IndexKey::Column(y)) => {
                    !x.name.eq_ignore_ascii_case(&y.name)
                        || effective_sort_order(x.order) != effective_sort_order(y.order)
                        || effective_nulls_order(x.order, x.nulls)
                            != effective_nulls_order(y.order, y.nulls)
                        || x.prefix_length != y.prefix_length
                }
                (IndexKey::Expression(x), IndexKey::Expression(y)) => {
                    normalize_sql_case(x) != normalize_sql_case(y)
                }
                // A column part and an expression part are never the same key.
                _ => true,
            })
    }

    /// Returns true if this table has any changes.
    #[must_use]
    pub const fn has_changes(&self) -> bool {
        !self.column_diffs.is_empty()
            || !self.fk_diffs.is_empty()
            || !self.index_diffs.is_empty()
            || !self.check_diffs.is_empty()
    }

    /// Total number of individual changes across columns, foreign keys,
    /// indexes, and table-level `CHECK` constraints.
    #[must_use]
    pub const fn change_count(&self) -> usize {
        self.column_diffs.len()
            + self.fk_diffs.len()
            + self.index_diffs.len()
            + self.check_diffs.len()
    }
}

/// Diff for a single view between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViewDiff {
    /// View name (qualified with schema if applicable).
    pub view_name: String,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Column diffs within this view.
    pub column_diffs: Vec<ColumnDiff>,
    /// Previous definition when the definition changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_definition: Option<String>,
    /// New definition when the definition changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_definition: Option<String>,
}

impl ViewDiff {
    /// Creates a new view diff for a modified view.
    #[must_use]
    pub fn modified(old_view: &View, new_view: &View) -> Self {
        let column_diffs =
            diff_columns_with(&old_view.columns, &new_view.columns, view_columns_differ);
        let definition_changed = old_view.definition != new_view.definition;
        let (old_definition, new_definition) = if definition_changed {
            (old_view.definition.clone(), new_view.definition.clone())
        } else {
            (None, None)
        };

        Self {
            view_name: new_view.qualified_name(),
            change_kind: ChangeKind::Modified,
            column_diffs,
            old_definition,
            new_definition,
        }
    }

    /// Returns true if this view has any changes.
    #[must_use]
    pub const fn has_changes(&self) -> bool {
        !self.column_diffs.is_empty() || self.definition_changed()
    }

    /// Returns true when the view definition changed.
    #[must_use]
    pub const fn definition_changed(&self) -> bool {
        self.old_definition.is_some() || self.new_definition.is_some()
    }
}

/// Diff for a single enum value between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnumValueDiff {
    /// Enum value label.
    pub value: String,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Previous position in the enum value list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_position: Option<usize>,
    /// New position in the enum value list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_position: Option<usize>,
}

impl EnumValueDiff {
    /// Creates a diff for an enum value added at `new_position`.
    #[must_use]
    pub fn added(value: &str, new_position: usize) -> Self {
        Self {
            value: value.to_string(),
            change_kind: ChangeKind::Added,
            old_position: None,
            new_position: Some(new_position),
        }
    }

    /// Creates a diff for an enum value removed from `old_position`.
    #[must_use]
    pub fn removed(value: &str, old_position: usize) -> Self {
        Self {
            value: value.to_string(),
            change_kind: ChangeKind::Removed,
            old_position: Some(old_position),
            new_position: None,
        }
    }

    /// Creates a diff for an enum value moved from `old_position` to `new_position`.
    #[must_use]
    pub fn modified(value: &str, old_position: usize, new_position: usize) -> Self {
        Self {
            value: value.to_string(),
            change_kind: ChangeKind::Modified,
            old_position: Some(old_position),
            new_position: Some(new_position),
        }
    }
}

/// Diff for a single enum between two schemas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnumDiff {
    /// Enum name (qualified with schema if applicable).
    pub enum_name: String,
    /// Kind of change.
    pub change_kind: ChangeKind,
    /// Enum value diffs within this enum.
    pub value_diffs: Vec<EnumValueDiff>,
}

impl EnumDiff {
    /// Creates a new enum diff for a modified enum.
    #[must_use]
    pub fn modified(old_enum: &Enum, new_enum: &Enum) -> Self {
        let old_map: HashMap<&str, usize> = old_enum
            .values
            .iter()
            .enumerate()
            .map(|(index, value)| (value.as_str(), index))
            .collect();
        let new_map: HashMap<&str, usize> = new_enum
            .values
            .iter()
            .enumerate()
            .map(|(index, value)| (value.as_str(), index))
            .collect();

        let old_values: HashSet<&str> = old_map.keys().copied().collect();
        let new_values: HashSet<&str> = new_map.keys().copied().collect();

        let mut value_diffs = Vec::new();

        for value in old_values.difference(&new_values) {
            value_diffs.push(EnumValueDiff::removed(value, old_map[value]));
        }

        for value in new_values.difference(&old_values) {
            value_diffs.push(EnumValueDiff::added(value, new_map[value]));
        }

        for value in old_values.intersection(&new_values) {
            let old_position = old_map[value];
            let new_position = new_map[value];
            if old_position != new_position {
                value_diffs.push(EnumValueDiff::modified(value, old_position, new_position));
            }
        }

        value_diffs.sort_by(|left, right| left.value.cmp(&right.value));

        Self {
            enum_name: new_enum.qualified_name(),
            change_kind: ChangeKind::Modified,
            value_diffs,
        }
    }

    /// Returns true if this enum has any changes.
    #[must_use]
    pub const fn has_changes(&self) -> bool {
        !self.value_diffs.is_empty()
    }
}

/// Complete diff between two schemas.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SchemaDiff {
    /// Names of tables that were added.
    pub added_tables: Vec<String>,
    /// Names of tables that were removed.
    pub removed_tables: Vec<String>,
    /// Diffs for tables that were modified.
    pub modified_tables: Vec<TableDiff>,
    /// Names of views that were added.
    pub added_views: Vec<String>,
    /// Names of views that were removed.
    pub removed_views: Vec<String>,
    /// Diffs for views that were modified.
    pub modified_views: Vec<ViewDiff>,
    /// Names of enums that were added.
    pub added_enums: Vec<String>,
    /// Names of enums that were removed.
    pub removed_enums: Vec<String>,
    /// Diffs for enums that were modified.
    pub modified_enums: Vec<EnumDiff>,
    /// Summary statistics.
    pub summary: DiffSummary,
}

impl SchemaDiff {
    /// Returns true if there are no changes between the schemas.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.summary.is_empty()
    }

    /// Returns the total number of changes.
    #[must_use]
    pub const fn total_changes(&self) -> usize {
        self.summary.total_changes()
    }

    /// Returns all table names that have any kind of change.
    #[must_use]
    pub fn changed_table_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        names.extend(self.added_tables.iter().map(String::as_str));
        names.extend(self.removed_tables.iter().map(String::as_str));
        names.extend(self.modified_tables.iter().map(|t| t.table_name.as_str()));
        names
    }
}

/// Identity key for matching views across schemas.
///
/// Built from the (lowercased schema, lowercased name) pair so that the
/// match is stable regardless of how the upstream parser or introspector
/// composes its `View.id` field.
fn view_identity(view: &View) -> (String, String) {
    let schema = view.schema_name.as_deref().unwrap_or("").to_lowercase();
    (schema, view.name.to_lowercase())
}

/// Identity key for matching enums across schemas. See `view_identity`.
fn enum_identity(enum_type: &Enum) -> (String, String) {
    let schema = enum_type
        .schema_name
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    (schema, enum_type.name.to_lowercase())
}

/// Compare two schemas and produce a diff.
///
/// # Arguments
///
/// * `before` - The original schema.
/// * `after` - The new schema to compare against.
///
/// # Returns
///
/// A `SchemaDiff` containing all detected changes.
#[must_use]
#[allow(clippy::too_many_lines)] // Aggregating per-kind diffs in one place keeps summary logic aligned.
pub fn diff_schemas(before: &Schema, after: &Schema) -> SchemaDiff {
    let before_map: HashMap<&str, &Table> = before
        .tables
        .iter()
        .map(|t| (t.stable_id.as_str(), t))
        .collect();
    let after_map: HashMap<&str, &Table> = after
        .tables
        .iter()
        .map(|t| (t.stable_id.as_str(), t))
        .collect();

    let before_ids: HashSet<&str> = before_map.keys().copied().collect();
    let after_ids: HashSet<&str> = after_map.keys().copied().collect();
    let before_view_map: HashMap<(String, String), &View> = before
        .views
        .iter()
        .map(|view| (view_identity(view), view))
        .collect();
    let after_view_map: HashMap<(String, String), &View> = after
        .views
        .iter()
        .map(|view| (view_identity(view), view))
        .collect();
    let before_view_ids: HashSet<&(String, String)> = before_view_map.keys().collect();
    let after_view_ids: HashSet<&(String, String)> = after_view_map.keys().collect();
    let before_enum_map: HashMap<(String, String), &Enum> = before
        .enums
        .iter()
        .map(|enum_type| (enum_identity(enum_type), enum_type))
        .collect();
    let after_enum_map: HashMap<(String, String), &Enum> = after
        .enums
        .iter()
        .map(|enum_type| (enum_identity(enum_type), enum_type))
        .collect();
    let before_enum_ids: HashSet<&(String, String)> = before_enum_map.keys().collect();
    let after_enum_ids: HashSet<&(String, String)> = after_enum_map.keys().collect();

    let mut added_tables = Vec::new();
    let mut removed_tables = Vec::new();
    let mut modified_tables = Vec::new();
    let mut added_views = Vec::new();
    let mut removed_views = Vec::new();
    let mut modified_views = Vec::new();
    let mut added_enums = Vec::new();
    let mut removed_enums = Vec::new();
    let mut modified_enums = Vec::new();

    // Removed tables
    for id in before_ids.difference(&after_ids) {
        let table = before_map[*id];
        removed_tables.push(table.qualified_name());
    }

    // Added tables
    for id in after_ids.difference(&before_ids) {
        let table = after_map[*id];
        added_tables.push(table.qualified_name());
    }

    // Modified tables
    for id in before_ids.intersection(&after_ids) {
        let old_table = before_map[*id];
        let new_table = after_map[*id];
        let diff = TableDiff::modified(old_table, new_table);
        if diff.has_changes() {
            modified_tables.push(diff);
        }
    }

    for id in before_view_ids.difference(&after_view_ids) {
        let view = before_view_map[*id];
        removed_views.push(view.qualified_name());
    }

    for id in after_view_ids.difference(&before_view_ids) {
        let view = after_view_map[*id];
        added_views.push(view.qualified_name());
    }

    for id in before_view_ids.intersection(&after_view_ids) {
        let old_view = before_view_map[*id];
        let new_view = after_view_map[*id];
        let diff = ViewDiff::modified(old_view, new_view);
        if diff.has_changes() {
            modified_views.push(diff);
        }
    }

    for id in before_enum_ids.difference(&after_enum_ids) {
        let enum_type = before_enum_map[*id];
        removed_enums.push(enum_type.qualified_name());
    }

    for id in after_enum_ids.difference(&before_enum_ids) {
        let enum_type = after_enum_map[*id];
        added_enums.push(enum_type.qualified_name());
    }

    for id in before_enum_ids.intersection(&after_enum_ids) {
        let old_enum = before_enum_map[*id];
        let new_enum = after_enum_map[*id];
        let diff = EnumDiff::modified(old_enum, new_enum);
        if diff.has_changes() {
            modified_enums.push(diff);
        }
    }

    // Sort for consistent output
    added_tables.sort();
    removed_tables.sort();
    modified_tables.sort_by(|left, right| left.table_name.cmp(&right.table_name));
    added_views.sort();
    removed_views.sort();
    modified_views.sort_by(|left, right| left.view_name.cmp(&right.view_name));
    added_enums.sort();
    removed_enums.sort();
    modified_enums.sort_by(|left, right| left.enum_name.cmp(&right.enum_name));

    // Calculate summary
    let columns_changed: usize = modified_tables.iter().map(|t| t.column_diffs.len()).sum();
    let foreign_keys_changed: usize = modified_tables.iter().map(|t| t.fk_diffs.len()).sum();
    let indexes_changed: usize = modified_tables.iter().map(|t| t.index_diffs.len()).sum();
    let check_constraints_changed: usize =
        modified_tables.iter().map(|t| t.check_diffs.len()).sum();
    let view_columns_changed: usize = modified_views
        .iter()
        .map(|view| view.column_diffs.len())
        .sum();
    let view_definitions_changed: usize = modified_views
        .iter()
        .filter(|view| view.definition_changed())
        .count();
    let enum_values_changed: usize = modified_enums
        .iter()
        .map(|enum_| enum_.value_diffs.len())
        .sum();

    let summary = DiffSummary {
        tables_added: added_tables.len(),
        tables_removed: removed_tables.len(),
        tables_modified: modified_tables.len(),
        columns_changed,
        foreign_keys_changed,
        indexes_changed,
        check_constraints_changed,
        views_added: added_views.len(),
        views_removed: removed_views.len(),
        views_modified: modified_views.len(),
        view_columns_changed,
        view_definitions_changed,
        enums_added: added_enums.len(),
        enums_removed: removed_enums.len(),
        enums_modified: modified_enums.len(),
        enum_values_changed,
    };

    SchemaDiff {
        added_tables,
        removed_tables,
        modified_tables,
        added_views,
        removed_views,
        modified_views,
        added_enums,
        removed_enums,
        modified_enums,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ColumnId, ReferentialAction, TableId};

    fn create_test_table(
        name: &str,
        columns: Vec<(&str, &str, bool, bool)>,
        fks: Vec<(&str, Vec<&str>, &str, Vec<&str>)>,
    ) -> Table {
        Table {
            id: TableId(0),
            stable_id: name.to_string(),
            schema_name: None,
            name: name.to_string(),
            columns: columns
                .into_iter()
                .enumerate()
                .map(|(i, (name, dtype, nullable, pk))| Column {
                    id: ColumnId(i as u64),
                    name: name.to_string(),
                    data_type: dtype.to_string(),
                    nullable,
                    is_primary_key: pk,
                    comment: None,
                    enum_values: None,
                    semantics: crate::model::ColumnSemantics::default(),
                })
                .collect(),
            foreign_keys: fks
                .into_iter()
                .map(|(name, from_cols, to_table, to_cols)| ForeignKey {
                    name: if name.is_empty() {
                        None
                    } else {
                        Some(name.to_string())
                    },
                    from_columns: from_cols.into_iter().map(ToString::to_string).collect(),
                    to_schema: None,
                    to_table: to_table.to_string(),
                    to_columns: to_cols.into_iter().map(ToString::to_string).collect(),
                    on_delete: ReferentialAction::NoAction,
                    on_update: ReferentialAction::NoAction,
                })
                .collect(),
            indexes: vec![],
            primary_key_name: None,
            check_constraints: Vec::new(),
            comment: None,
        }
    }

    fn create_test_view(name: &str, columns: Vec<(&str, &str)>, definition: Option<&str>) -> View {
        View {
            id: name.to_string(),
            schema_name: None,
            name: name.to_string(),
            columns: columns
                .into_iter()
                .enumerate()
                .map(|(index, (column_name, data_type))| Column {
                    id: ColumnId(index as u64),
                    name: column_name.to_string(),
                    data_type: data_type.to_string(),
                    nullable: true,
                    is_primary_key: false,
                    comment: None,
                    enum_values: None,
                    semantics: crate::model::ColumnSemantics::default(),
                })
                .collect(),
            definition: definition.map(ToString::to_string),
        }
    }

    fn create_test_enum(name: &str, values: &[&str]) -> Enum {
        Enum {
            id: name.to_string(),
            schema_name: None,
            name: name.to_string(),
            values: values.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn test_empty_schemas() {
        let before = Schema::default();
        let after = Schema::default();

        let diff = diff_schemas(&before, &after);

        assert!(diff.is_empty());
        assert!(diff.added_tables.is_empty());
        assert!(diff.removed_tables.is_empty());
        assert!(diff.modified_tables.is_empty());
    }

    #[test]
    fn inline_enum_value_change_is_modified_even_with_same_data_type() {
        let with_values = |values: &[&str]| {
            let mut table =
                create_test_table("orders", vec![("status", "enum", true, false)], vec![]);
            table.columns[0].enum_values = Some(values.iter().map(ToString::to_string).collect());
            Schema {
                tables: vec![table],
                ..Default::default()
            }
        };

        let diff = diff_schemas(&with_values(&["new", "paid"]), &with_values(&["new"]));

        let column_diffs = &diff.modified_tables[0].column_diffs;
        assert_eq!(column_diffs.len(), 1);
        assert_eq!(column_diffs[0].change_kind, ChangeKind::Modified);
    }

    #[test]
    fn test_added_table() {
        let before = Schema::default();
        let after = Schema {
            tables: vec![create_test_table(
                "users",
                vec![("id", "bigint", false, true)],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert!(!diff.is_empty());
        assert_eq!(diff.added_tables, vec!["users"]);
        assert!(diff.removed_tables.is_empty());
        assert!(diff.modified_tables.is_empty());
        assert_eq!(diff.summary.tables_added, 1);
    }

    #[test]
    fn test_removed_table() {
        let before = Schema {
            tables: vec![create_test_table(
                "users",
                vec![("id", "bigint", false, true)],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };
        let after = Schema::default();

        let diff = diff_schemas(&before, &after);

        assert!(!diff.is_empty());
        assert!(diff.added_tables.is_empty());
        assert_eq!(diff.removed_tables, vec!["users"]);
        assert!(diff.modified_tables.is_empty());
        assert_eq!(diff.summary.tables_removed, 1);
    }

    #[test]
    fn test_modified_table_added_column() {
        let before = Schema {
            tables: vec![create_test_table(
                "users",
                vec![("id", "bigint", false, true)],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![create_test_table(
                "users",
                vec![
                    ("id", "bigint", false, true),
                    ("email", "varchar(255)", false, false),
                ],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert!(diff.added_tables.is_empty());
        assert!(diff.removed_tables.is_empty());
        assert_eq!(diff.modified_tables.len(), 1);

        let table_diff = &diff.modified_tables[0];
        assert_eq!(table_diff.table_name, "users");
        assert_eq!(table_diff.change_kind, ChangeKind::Modified);
        assert_eq!(table_diff.column_diffs.len(), 1);

        let col_diff = &table_diff.column_diffs[0];
        assert_eq!(col_diff.column_name, "email");
        assert_eq!(col_diff.change_kind, ChangeKind::Added);
        assert!(col_diff.old_value.is_none());
        assert!(col_diff.new_value.is_some());
    }

    #[test]
    fn test_modified_table_removed_column() {
        let before = Schema {
            tables: vec![create_test_table(
                "users",
                vec![
                    ("id", "bigint", false, true),
                    ("email", "varchar(255)", false, false),
                ],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![create_test_table(
                "users",
                vec![("id", "bigint", false, true)],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.modified_tables.len(), 1);
        let table_diff = &diff.modified_tables[0];
        assert_eq!(table_diff.column_diffs.len(), 1);

        let col_diff = &table_diff.column_diffs[0];
        assert_eq!(col_diff.column_name, "email");
        assert_eq!(col_diff.change_kind, ChangeKind::Removed);
    }

    #[test]
    fn test_modified_column_type() {
        let before = Schema {
            tables: vec![create_test_table(
                "users",
                vec![("id", "int", false, true)],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![create_test_table(
                "users",
                vec![("id", "bigint", false, true)],
                vec![],
            )],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.modified_tables.len(), 1);
        let table_diff = &diff.modified_tables[0];
        assert_eq!(table_diff.column_diffs.len(), 1);

        let col_diff = &table_diff.column_diffs[0];
        assert_eq!(col_diff.column_name, "id");
        assert_eq!(col_diff.change_kind, ChangeKind::Modified);
        assert_eq!(col_diff.old_value.as_ref().unwrap().data_type, "int");
        assert_eq!(col_diff.new_value.as_ref().unwrap().data_type, "bigint");
    }

    #[test]
    fn test_added_foreign_key() {
        let before = Schema {
            tables: vec![
                create_test_table("users", vec![("id", "bigint", false, true)], vec![]),
                create_test_table("posts", vec![("id", "bigint", false, true)], vec![]),
            ],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![
                create_test_table("users", vec![("id", "bigint", false, true)], vec![]),
                create_test_table(
                    "posts",
                    vec![
                        ("id", "bigint", false, true),
                        ("user_id", "bigint", false, false),
                    ],
                    vec![("fk_posts_user", vec!["user_id"], "users", vec!["id"])],
                ),
            ],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.modified_tables.len(), 1);
        let posts_diff = diff
            .modified_tables
            .iter()
            .find(|t| t.table_name == "posts")
            .unwrap();
        assert_eq!(posts_diff.column_diffs.len(), 1); // user_id added
        assert_eq!(posts_diff.fk_diffs.len(), 1); // FK added
    }

    #[test]
    fn test_index_sort_order_change_is_detected() {
        use crate::model::{Index, IndexColumn, IndexKey, SortOrder};

        let make = |order: Option<SortOrder>| Schema {
            tables: vec![Table {
                indexes: vec![Index {
                    name: Some("idx_a".to_string()),
                    key_parts: vec![IndexKey::Column(IndexColumn {
                        name: "a".to_string(),
                        order,
                        nulls: None,
                        prefix_length: None,
                    })],
                    is_unique: false,
                    predicate: None,
                    included_columns: Vec::new(),
                    method: None,
                }],
                ..create_test_table("t", vec![("a", "int", false, false)], vec![])
            }],
            views: vec![],
            enums: vec![],
        };

        // ASC -> DESC is a real change and must be reported.
        let diff = diff_schemas(&make(Some(SortOrder::Asc)), &make(Some(SortOrder::Desc)));
        assert_eq!(diff.summary.indexes_changed, 1);

        // An unspecified order defaults to ASC, so an implicit ASC matches an
        // explicit ASC (no spurious change).
        let implicit_asc = diff_schemas(&make(None), &make(Some(SortOrder::Asc)));
        assert!(implicit_asc.is_empty());

        // ...but an implicit ASC still differs from an explicit DESC.
        let implicit_vs_desc = diff_schemas(&make(None), &make(Some(SortOrder::Desc)));
        assert_eq!(implicit_vs_desc.summary.indexes_changed, 1);
    }

    #[test]
    fn test_index_prefix_length_change_is_detected() {
        use crate::model::{Index, IndexColumn, IndexKey};

        let make = |prefix_length: Option<u32>| Schema {
            tables: vec![Table {
                indexes: vec![Index {
                    name: Some("idx_a".to_string()),
                    key_parts: vec![IndexKey::Column(IndexColumn {
                        name: "a".to_string(),
                        order: None,
                        nulls: None,
                        prefix_length,
                    })],
                    is_unique: false,
                    predicate: None,
                    included_columns: Vec::new(),
                    method: None,
                }],
                ..create_test_table("t", vec![("a", "text", false, false)], vec![])
            }],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&make(Some(10)), &make(Some(20)));
        assert_eq!(diff.summary.indexes_changed, 1);
    }

    #[test]
    fn test_unnamed_foreign_keys_with_ambiguous_column_names_are_distinct() {
        let before = Schema {
            tables: vec![
                create_test_table(
                    "targets",
                    vec![
                        ("id1", "bigint", false, true),
                        ("id2", "bigint", false, true),
                    ],
                    vec![],
                ),
                create_test_table(
                    "child",
                    vec![
                        ("a_b", "bigint", false, false),
                        ("c", "bigint", false, false),
                        ("a", "bigint", false, false),
                        ("b_c", "bigint", false, false),
                    ],
                    vec![
                        ("", vec!["a_b", "c"], "targets", vec!["id1", "id2"]),
                        ("", vec!["a", "b_c"], "targets", vec!["id1", "id2"]),
                    ],
                ),
            ],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![
                create_test_table(
                    "targets",
                    vec![
                        ("id1", "bigint", false, true),
                        ("id2", "bigint", false, true),
                    ],
                    vec![],
                ),
                create_test_table(
                    "child",
                    vec![
                        ("a_b", "bigint", false, false),
                        ("c", "bigint", false, false),
                        ("a", "bigint", false, false),
                        ("b_c", "bigint", false, false),
                    ],
                    vec![
                        ("", vec!["a", "b_c"], "targets", vec!["id1", "id2"]),
                        ("", vec!["a_b", "c"], "targets", vec!["id1", "id2"]),
                    ],
                ),
            ],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert!(diff.is_empty());
        assert!(diff.added_tables.is_empty());
        assert!(diff.removed_tables.is_empty());
        assert!(diff.modified_tables.is_empty());
    }

    #[test]
    fn test_unnamed_foreign_keys_ignore_column_order_when_pairs_match() {
        let before = Schema {
            tables: vec![
                create_test_table(
                    "users",
                    vec![
                        ("id", "bigint", false, true),
                        ("tenant_id", "bigint", false, true),
                    ],
                    vec![],
                ),
                create_test_table(
                    "posts",
                    vec![
                        ("id", "bigint", false, true),
                        ("user_id", "bigint", false, false),
                        ("tenant_id", "bigint", false, false),
                    ],
                    vec![(
                        "",
                        vec!["user_id", "tenant_id"],
                        "users",
                        vec!["id", "tenant_id"],
                    )],
                ),
            ],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![
                create_test_table(
                    "users",
                    vec![
                        ("id", "bigint", false, true),
                        ("tenant_id", "bigint", false, true),
                    ],
                    vec![],
                ),
                create_test_table(
                    "posts",
                    vec![
                        ("id", "bigint", false, true),
                        ("user_id", "bigint", false, false),
                        ("tenant_id", "bigint", false, false),
                    ],
                    vec![(
                        "",
                        vec!["tenant_id", "user_id"],
                        "users",
                        vec!["tenant_id", "id"],
                    )],
                ),
            ],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert!(diff.is_empty());
    }

    #[test]
    fn test_modified_foreign_key_on_delete_action_is_detected() {
        let mut before_table = create_test_table(
            "posts",
            vec![
                ("id", "bigint", false, true),
                ("user_id", "bigint", false, false),
            ],
            vec![("fk_posts_user", vec!["user_id"], "users", vec!["id"])],
        );
        before_table.foreign_keys[0].on_delete = ReferentialAction::NoAction;

        let mut after_table = create_test_table(
            "posts",
            vec![
                ("id", "bigint", false, true),
                ("user_id", "bigint", false, false),
            ],
            vec![("fk_posts_user", vec!["user_id"], "users", vec!["id"])],
        );
        after_table.foreign_keys[0].on_delete = ReferentialAction::Cascade;

        let before = Schema {
            tables: vec![
                create_test_table("users", vec![("id", "bigint", false, true)], vec![]),
                before_table,
            ],
            views: vec![],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![
                create_test_table("users", vec![("id", "bigint", false, true)], vec![]),
                after_table,
            ],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        let posts_diff = diff
            .modified_tables
            .iter()
            .find(|t| t.table_name == "posts")
            .expect("posts should be marked as modified");
        assert_eq!(posts_diff.fk_diffs.len(), 1);
        assert_eq!(posts_diff.fk_diffs[0].change_kind, ChangeKind::Modified);
        let new_value = posts_diff.fk_diffs[0]
            .new_value
            .as_ref()
            .expect("modified FK should carry new value");
        assert_eq!(new_value.on_delete, ReferentialAction::Cascade);
    }

    #[test]
    fn test_foreign_key_target_case_difference_is_not_a_change() {
        // A case-only difference in the FK target table/schema must not surface
        // as a modification (named FK) or as an add/remove pair (unnamed FK),
        // matching the case-insensitive treatment of all other identifiers.
        let make_schema = |to_table: &str| Schema {
            tables: vec![
                create_test_table("users", vec![("id", "bigint", false, true)], vec![]),
                create_test_table(
                    "posts",
                    vec![
                        ("id", "bigint", false, true),
                        ("user_id", "bigint", false, false),
                    ],
                    vec![
                        ("fk_posts_user", vec!["user_id"], to_table, vec!["id"]),
                        ("", vec!["user_id"], to_table, vec!["id"]),
                    ],
                ),
            ],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&make_schema("users"), &make_schema("Users"));

        assert!(
            diff.modified_tables.is_empty(),
            "case-only FK target rename should not be reported as a change: {:?}",
            diff.modified_tables
        );
    }

    #[test]
    fn test_added_view() {
        let before = Schema::default();
        let after = Schema {
            tables: vec![],
            views: vec![create_test_view(
                "active_users",
                vec![("id", "int")],
                Some("SELECT id FROM users"),
            )],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.added_views, vec!["active_users"]);
        assert_eq!(diff.summary.views_added, 1);
    }

    #[test]
    fn test_modified_view_tracks_columns_and_definition() {
        let before = Schema {
            tables: vec![],
            views: vec![create_test_view(
                "active_users",
                vec![("id", "int"), ("email", "text")],
                Some("SELECT id, email FROM users"),
            )],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![],
            views: vec![create_test_view(
                "active_users",
                vec![("id", "int")],
                Some("SELECT id FROM users"),
            )],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.modified_views.len(), 1);
        let view_diff = &diff.modified_views[0];
        assert_eq!(view_diff.view_name, "active_users");
        assert_eq!(view_diff.column_diffs.len(), 1);
        assert!(view_diff.definition_changed());
        assert_eq!(diff.summary.views_modified, 1);
        assert_eq!(diff.summary.view_columns_changed, 1);
        assert_eq!(diff.summary.view_definitions_changed, 1);
    }

    #[test]
    fn test_modified_view_ignores_unknown_column_metadata_from_sql_parser() {
        let before = Schema {
            tables: vec![],
            views: vec![create_test_view(
                "active_users",
                vec![("id", "unknown"), ("email", "unknown")],
                Some("SELECT id, email FROM users"),
            )],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![],
            views: vec![View {
                id: "active_users".to_string(),
                schema_name: None,
                name: "active_users".to_string(),
                columns: vec![
                    Column {
                        id: ColumnId(0),
                        name: "id".to_string(),
                        data_type: "integer".to_string(),
                        nullable: false,
                        is_primary_key: false,
                        comment: None,
                        enum_values: None,
                        semantics: crate::model::ColumnSemantics::default(),
                    },
                    Column {
                        id: ColumnId(1),
                        name: "email".to_string(),
                        data_type: "text".to_string(),
                        nullable: false,
                        is_primary_key: false,
                        comment: None,
                        enum_values: None,
                        semantics: crate::model::ColumnSemantics::default(),
                    },
                ],
                definition: Some("SELECT id, email FROM users".to_string()),
            }],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert!(diff.modified_views.is_empty());
        assert_eq!(diff.summary.view_columns_changed, 0);
    }

    #[test]
    fn test_modified_view_still_tracks_known_column_type_changes() {
        let before = Schema {
            tables: vec![],
            views: vec![create_test_view(
                "active_users",
                vec![("id", "integer")],
                Some("SELECT id FROM users"),
            )],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![],
            views: vec![create_test_view(
                "active_users",
                vec![("id", "bigint")],
                Some("SELECT id FROM users"),
            )],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.modified_views.len(), 1);
        assert_eq!(diff.modified_views[0].column_diffs.len(), 1);
        assert_eq!(diff.summary.view_columns_changed, 1);
    }

    #[test]
    fn test_modified_enum_tracks_removed_and_reordered_values() {
        let before = Schema {
            tables: vec![],
            views: vec![],
            enums: vec![create_test_enum(
                "status",
                &["draft", "published", "archived"],
            )],
        };
        let after = Schema {
            tables: vec![],
            views: vec![],
            enums: vec![create_test_enum("status", &["published", "draft"])],
        };

        let diff = diff_schemas(&before, &after);

        assert_eq!(diff.modified_enums.len(), 1);
        let enum_diff = &diff.modified_enums[0];
        assert_eq!(enum_diff.enum_name, "status");
        assert_eq!(enum_diff.value_diffs.len(), 3);
        assert!(
            enum_diff
                .value_diffs
                .iter()
                .any(|value| value.value == "archived" && value.change_kind == ChangeKind::Removed)
        );
        assert!(
            enum_diff
                .value_diffs
                .iter()
                .any(|value| value.value == "draft" && value.change_kind == ChangeKind::Modified)
        );
        assert_eq!(diff.summary.enums_modified, 1);
        assert_eq!(diff.summary.enum_values_changed, 3);
    }

    #[test]
    fn test_view_diff_matches_by_qualified_name_regardless_of_id() {
        let before = Schema {
            tables: vec![],
            views: vec![View {
                id: "public.active_users".to_string(),
                schema_name: Some("public".to_string()),
                name: "active_users".to_string(),
                columns: vec![Column {
                    id: ColumnId(0),
                    name: "id".to_string(),
                    data_type: "int".to_string(),
                    nullable: true,
                    is_primary_key: false,
                    comment: None,
                    enum_values: None,
                    semantics: crate::model::ColumnSemantics::default(),
                }],
                definition: Some("SELECT id FROM users".to_string()),
            }],
            enums: vec![],
        };
        let after = Schema {
            tables: vec![],
            views: vec![View {
                // Different `id` representation (e.g. introspect vs parser drift),
                // but the qualified name is the same so it must match.
                id: "v_42".to_string(),
                schema_name: Some("Public".to_string()),
                name: "Active_Users".to_string(),
                columns: vec![Column {
                    id: ColumnId(0),
                    name: "id".to_string(),
                    data_type: "int".to_string(),
                    nullable: true,
                    is_primary_key: false,
                    comment: None,
                    enum_values: None,
                    semantics: crate::model::ColumnSemantics::default(),
                }],
                definition: Some("SELECT id FROM users WHERE active".to_string()),
            }],
            enums: vec![],
        };

        let diff = diff_schemas(&before, &after);

        assert!(diff.added_views.is_empty(), "expected no added views");
        assert!(diff.removed_views.is_empty(), "expected no removed views");
        assert_eq!(diff.modified_views.len(), 1);
        assert!(diff.modified_views[0].definition_changed());
    }

    #[test]
    fn test_enum_diff_matches_by_qualified_name_regardless_of_id() {
        let before = Schema {
            tables: vec![],
            views: vec![],
            enums: vec![Enum {
                id: "public.status".to_string(),
                schema_name: Some("public".to_string()),
                name: "status".to_string(),
                values: vec!["draft".to_string()],
            }],
        };
        let after = Schema {
            tables: vec![],
            views: vec![],
            enums: vec![Enum {
                id: "enum_99".to_string(),
                schema_name: Some("Public".to_string()),
                name: "Status".to_string(),
                values: vec!["draft".to_string(), "published".to_string()],
            }],
        };

        let diff = diff_schemas(&before, &after);

        assert!(diff.added_enums.is_empty());
        assert!(diff.removed_enums.is_empty());
        assert_eq!(diff.modified_enums.len(), 1);
        assert!(
            diff.modified_enums[0]
                .value_diffs
                .iter()
                .any(|value| value.value == "published")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)] // The literal JSON spells out the full wire format.
    fn test_schema_diff_json_wire_format() {
        let mut users_before = create_test_table(
            "users",
            vec![
                ("id", "bigint", false, true),
                ("email", "text", false, false),
                ("org_id", "bigint", true, false),
            ],
            vec![],
        );
        users_before.columns[1].comment = Some("login".to_string());
        let orgs = create_test_table("orgs", vec![("id", "bigint", false, true)], vec![]);
        let legacy = create_test_table("legacy", vec![("id", "bigint", false, true)], vec![]);
        let status = |values: &[&str]| Enum {
            id: "status".to_string(),
            schema_name: None,
            name: "status".to_string(),
            values: values.iter().map(ToString::to_string).collect(),
        };
        let before = Schema {
            tables: vec![orgs.clone(), users_before, legacy],
            views: vec![View {
                id: "active_users".to_string(),
                schema_name: None,
                name: "active_users".to_string(),
                columns: vec![],
                definition: Some("SELECT id FROM users".to_string()),
            }],
            enums: vec![status(&["active", "inactive"])],
        };

        let mut users_after = create_test_table(
            "users",
            vec![
                ("id", "bigint", false, true),
                ("email", "varchar(255)", false, false),
                ("org_id", "bigint", true, false),
            ],
            vec![("users_org_fkey", vec!["org_id"], "orgs", vec!["id"])],
        );
        users_after.columns[1].comment = Some("login".to_string());
        let audit = create_test_table("audit_log", vec![("id", "bigint", false, true)], vec![]);
        let after = Schema {
            tables: vec![orgs, users_after, audit],
            views: vec![],
            enums: vec![status(&["active", "inactive", "archived"])],
        };

        let diff = diff_schemas(&before, &after);
        let expected = serde_json::json!({
            "added_tables": ["audit_log"],
            "removed_tables": ["legacy"],
            "modified_tables": [{
                "stable_id": "users",
                "table_name": "users",
                "change_kind": "modified",
                "column_diffs": [{
                    "column_name": "email",
                    "change_kind": "modified",
                    "old_value": {
                        "name": "email",
                        "data_type": "text",
                        "nullable": false,
                        "primary_key": false,
                        "comment": "login"
                    },
                    "new_value": {
                        "name": "email",
                        "data_type": "varchar(255)",
                        "nullable": false,
                        "primary_key": false,
                        "comment": "login"
                    }
                }],
                "fk_diffs": [{
                    "name": "users_org_fkey",
                    "change_kind": "added",
                    "old_value": null,
                    "new_value": {
                        "name": "users_org_fkey",
                        "from_columns": ["org_id"],
                        "to_table": "orgs",
                        "to_columns": ["id"]
                    }
                }]
            }],
            "added_views": [],
            "removed_views": ["active_users"],
            "modified_views": [],
            "added_enums": [],
            "removed_enums": [],
            "modified_enums": [{
                "enum_name": "status",
                "change_kind": "modified",
                "value_diffs": [{
                    "value": "archived",
                    "change_kind": "added",
                    "new_position": 2
                }]
            }],
            "summary": {
                "tables_added": 1,
                "tables_removed": 1,
                "tables_modified": 1,
                "columns_changed": 1,
                "foreign_keys_changed": 1,
                "indexes_changed": 0,
                "check_constraints_changed": 0,
                "views_added": 0,
                "views_removed": 1,
                "views_modified": 0,
                "view_columns_changed": 0,
                "view_definitions_changed": 0,
                "enums_added": 0,
                "enums_removed": 0,
                "enums_modified": 1,
                "enum_values_changed": 1
            }
        });
        assert_eq!(serde_json::to_value(&diff).unwrap(), expected);
        let parsed: SchemaDiff = serde_json::from_value(expected).unwrap();
        assert_eq!(parsed, diff);
    }

    #[test]
    fn test_index_predicate_change_is_detected() {
        let mut before = create_test_table("t", vec![("email", "text", false, false)], vec![]);
        before.indexes = vec![crate::model::Index::from_columns(
            Some("idx_email".to_string()),
            vec!["email".to_string()],
            false,
        )];
        // Same key, but the "after" index becomes partial.
        let mut after = before.clone();
        after.indexes[0].predicate = Some("active".to_string());

        let schema_before = Schema {
            tables: vec![before],
            views: vec![],
            enums: vec![],
        };
        let schema_after = Schema {
            tables: vec![after],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&schema_before, &schema_after);
        assert_eq!(diff.summary.indexes_changed, 1);
        assert_eq!(
            diff.modified_tables[0].index_diffs[0].change_kind,
            ChangeKind::Modified
        );
    }

    #[test]
    fn test_change_kind_display() {
        assert_eq!(format!("{}", ChangeKind::Added), "added");
        assert_eq!(format!("{}", ChangeKind::Removed), "removed");
        assert_eq!(format!("{}", ChangeKind::Modified), "modified");
    }

    #[test]
    fn test_column_default_change_is_detected() {
        let mut before = create_test_table("t", vec![("enabled", "boolean", false, false)], vec![]);
        before.columns[0].semantics.default_expression = Some("false".to_string());
        let mut after = before.clone();
        after.columns[0].semantics.default_expression = Some("true".to_string());

        let schema_before = Schema {
            tables: vec![before],
            views: vec![],
            enums: vec![],
        };
        let schema_after = Schema {
            tables: vec![after],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&schema_before, &schema_after);
        assert_eq!(diff.summary.columns_changed, 1);
        let table = &diff.modified_tables[0];
        assert_eq!(table.column_diffs.len(), 1);
        assert_eq!(table.column_diffs[0].change_kind, ChangeKind::Modified);
        assert_eq!(
            table.column_diffs[0]
                .new_value
                .as_ref()
                .unwrap()
                .semantics
                .default_expression
                .as_deref(),
            Some("true")
        );
    }

    #[test]
    fn test_column_check_change_is_detected() {
        let mut before = create_test_table("t", vec![("amount", "integer", false, false)], vec![]);
        before.columns[0].semantics.check_constraints = vec![crate::model::CheckConstraint {
            name: None,
            expression: "amount >= 0".to_string(),
        }];
        // Removing the column-level check must register as a change.
        let mut after = before.clone();
        after.columns[0].semantics.check_constraints.clear();

        let schema_before = Schema {
            tables: vec![before],
            views: vec![],
            enums: vec![],
        };
        let schema_after = Schema {
            tables: vec![after],
            views: vec![],
            enums: vec![],
        };

        let diff = diff_schemas(&schema_before, &schema_after);
        assert_eq!(diff.summary.columns_changed, 1);
    }

    #[test]
    fn test_table_check_constraint_add_remove_and_change() {
        let base = create_test_table("t", vec![("amount", "integer", false, false)], vec![]);

        let mut with_check = base.clone();
        with_check.check_constraints = vec![crate::model::CheckConstraint {
            name: Some("amount_positive".to_string()),
            expression: "amount >= 0".to_string(),
        }];

        let empty = Schema {
            tables: vec![base],
            views: vec![],
            enums: vec![],
        };
        let checked = Schema {
            tables: vec![with_check.clone()],
            views: vec![],
            enums: vec![],
        };

        // Added.
        let added = diff_schemas(&empty, &checked);
        assert_eq!(added.summary.check_constraints_changed, 1);
        assert_eq!(
            added.modified_tables[0].check_diffs[0].change_kind,
            ChangeKind::Added
        );

        // Removed.
        let removed = diff_schemas(&checked, &empty);
        assert_eq!(removed.summary.check_constraints_changed, 1);
        assert_eq!(
            removed.modified_tables[0].check_diffs[0].change_kind,
            ChangeKind::Removed
        );

        // Modified expression (same constraint name).
        let mut changed_table = with_check;
        changed_table.check_constraints[0].expression = "amount > 0".to_string();
        let changed = Schema {
            tables: vec![changed_table],
            views: vec![],
            enums: vec![],
        };
        let modified = diff_schemas(&checked, &changed);
        assert_eq!(modified.summary.check_constraints_changed, 1);
        assert_eq!(
            modified.modified_tables[0].check_diffs[0].change_kind,
            ChangeKind::Modified
        );
    }

    /// Table whose columns, FKs, indexes, and checks are all named after
    /// `names`; entries in `changed` get a different type, FK action, UNIQUE
    /// flag, and check expression.
    fn ordering_fixture_table(names: &[&str], changed: &[&str]) -> Table {
        use crate::model::{CheckConstraint, Index, IndexColumn, IndexKey};

        let is_changed = |name: &str| changed.contains(&name);
        let mut table = create_test_table(
            "t",
            names
                .iter()
                .map(|n| {
                    (
                        *n,
                        if is_changed(n) { "bigint" } else { "int" },
                        true,
                        false,
                    )
                })
                .collect(),
            names
                .iter()
                .map(|n| (*n, vec![*n], "other", vec!["id"]))
                .collect(),
        );
        for fk in &mut table.foreign_keys {
            if is_changed(fk.name.as_deref().unwrap_or_default()) {
                fk.on_delete = ReferentialAction::Cascade;
            }
        }
        table.indexes = names
            .iter()
            .map(|n| Index {
                name: Some((*n).to_string()),
                key_parts: vec![IndexKey::Column(IndexColumn {
                    name: (*n).to_string(),
                    order: None,
                    nulls: None,
                    prefix_length: None,
                })],
                is_unique: is_changed(n),
                predicate: None,
                included_columns: Vec::new(),
                method: None,
            })
            .collect();
        table.check_constraints = names
            .iter()
            .map(|n| CheckConstraint {
                name: Some((*n).to_string()),
                expression: if is_changed(n) { "x > 1" } else { "x > 0" }.to_string(),
            })
            .collect();
        table
    }

    #[test]
    fn test_child_diffs_are_ordered_deterministically() {
        // Remove "e"/"c", modify "a"/"d"/"b", add "z"/"y" in every child kind.
        let before_table = ordering_fixture_table(&["e", "c", "a", "d", "b", "h", "g", "f"], &[]);
        let after_table =
            ordering_fixture_table(&["z", "h", "d", "y", "a", "g", "f", "b"], &["a", "b", "d"]);

        let before = Schema {
            tables: vec![before_table],
            ..Schema::default()
        };
        let after = Schema {
            tables: vec![after_table],
            ..Schema::default()
        };

        let expected = vec![
            ("c", ChangeKind::Removed),
            ("e", ChangeKind::Removed),
            ("y", ChangeKind::Added),
            ("z", ChangeKind::Added),
            ("a", ChangeKind::Modified),
            ("b", ChangeKind::Modified),
            ("d", ChangeKind::Modified),
        ];

        let first = diff_schemas(&before, &after);
        let table = &first.modified_tables[0];
        let columns: Vec<_> = table
            .column_diffs
            .iter()
            .map(|d| (d.column_name.as_str(), d.change_kind))
            .collect();
        let fks: Vec<_> = table
            .fk_diffs
            .iter()
            .map(|d| (d.name.as_deref().unwrap_or_default(), d.change_kind))
            .collect();
        let indexes: Vec<_> = table
            .index_diffs
            .iter()
            .map(|d| (d.name.as_deref().unwrap_or_default(), d.change_kind))
            .collect();
        let checks: Vec<_> = table
            .check_diffs
            .iter()
            .map(|d| (d.name.as_deref().unwrap_or_default(), d.change_kind))
            .collect();
        assert_eq!(columns, expected);
        assert_eq!(fks, expected);
        assert_eq!(indexes, expected);
        assert_eq!(checks, expected);

        // Each run builds fresh hash maps with new random seeds; the output
        // must not depend on them.
        for _ in 0..32 {
            assert_eq!(diff_schemas(&before, &after), first);
        }
    }

    fn single_table_schema(table: Table) -> Schema {
        Schema {
            tables: vec![table],
            views: vec![],
            enums: vec![],
        }
    }

    #[test]
    fn unnamed_fk_matches_its_generated_name_by_shape() {
        let before = create_test_table(
            "orders",
            vec![("user_id", "int", false, false)],
            vec![("", vec!["user_id"], "users", vec!["id"])],
        );
        let mut after = create_test_table(
            "orders",
            vec![("user_id", "int", false, false)],
            vec![("orders_user_id_fkey", vec!["user_id"], "users", vec!["id"])],
        );
        let diff = diff_schemas(
            &single_table_schema(before.clone()),
            &single_table_schema(after.clone()),
        );
        assert!(
            diff.is_empty(),
            "same-shape FK must not be re-created: {diff:?}"
        );

        // A real attribute change on the paired FK is still reported, once.
        after.foreign_keys[0].on_delete = ReferentialAction::Cascade;
        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        let fk_diffs = &diff.modified_tables[0].fk_diffs;
        assert_eq!(fk_diffs.len(), 1);
        assert_eq!(fk_diffs[0].change_kind, ChangeKind::Modified);
        assert_eq!(fk_diffs[0].name.as_deref(), Some("orders_user_id_fkey"));
    }

    #[test]
    fn renamed_fk_with_both_names_is_not_paired_by_shape() {
        let before = create_test_table(
            "orders",
            vec![("user_id", "int", false, false)],
            vec![("fk_old", vec!["user_id"], "users", vec!["id"])],
        );
        let after = create_test_table(
            "orders",
            vec![("user_id", "int", false, false)],
            vec![("fk_new", vec!["user_id"], "users", vec!["id"])],
        );
        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        let kinds: Vec<ChangeKind> = diff.modified_tables[0]
            .fk_diffs
            .iter()
            .map(|fk| fk.change_kind)
            .collect();
        assert_eq!(kinds, vec![ChangeKind::Removed, ChangeKind::Added]);
    }

    #[test]
    fn unnamed_index_matches_its_generated_name_by_shape() {
        let mut before = create_test_table("users", vec![("email", "text", false, false)], vec![]);
        before.indexes = vec![crate::model::Index::from_columns(
            None,
            vec!["email".to_string()],
            true,
        )];
        let mut after = before.clone();
        after.indexes[0].name = Some("users_email_key".to_string());

        let diff = diff_schemas(
            &single_table_schema(before.clone()),
            &single_table_schema(after.clone()),
        );
        assert!(
            diff.is_empty(),
            "same-shape index must not be re-created: {diff:?}"
        );

        after.indexes[0].is_unique = false;
        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        let index_diffs = &diff.modified_tables[0].index_diffs;
        assert_eq!(index_diffs.len(), 1);
        assert_eq!(index_diffs[0].change_kind, ChangeKind::Modified);
    }

    fn unnamed_email_index(is_unique: bool) -> crate::model::Index {
        crate::model::Index::from_columns(None, vec!["email".to_string()], is_unique)
    }

    #[test]
    fn unnamed_indexes_sharing_a_key_are_all_diffed() {
        // `email text UNIQUE` plus `CREATE INDEX ON users (email)`: both are
        // unnamed and share the same key, so neither may hide the other.
        let mut before = create_test_table("users", vec![("email", "text", false, false)], vec![]);
        before.indexes = vec![unnamed_email_index(true), unnamed_email_index(false)];
        let mut after = before.clone();
        after.indexes = vec![unnamed_email_index(false)];

        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        let index_diffs = &diff.modified_tables[0].index_diffs;
        assert_eq!(index_diffs.len(), 1, "{index_diffs:?}");
        assert_eq!(index_diffs[0].change_kind, ChangeKind::Removed);
        assert!(
            index_diffs[0]
                .old_value
                .as_ref()
                .is_some_and(|old| old.unique)
        );
    }

    #[test]
    fn same_shape_indexes_pair_with_their_unchanged_generated_names() {
        let mut before = create_test_table("users", vec![("email", "text", false, false)], vec![]);
        before.indexes = vec![unnamed_email_index(true), unnamed_email_index(false)];
        let mut after = before.clone();
        after.indexes[0].name = Some("users_email_key".to_string());
        after.indexes[1].name = Some("users_email_idx".to_string());

        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        assert!(diff.is_empty(), "{diff:?}");
    }

    #[test]
    fn changed_index_does_not_take_another_unchanged_counterpart() {
        // The unnamed partial UNIQUE only gains a generated name, and the plain
        // index gains the predicate. Pairing them by their shared key would
        // report the UNIQUE as modified into a plain index.
        let partial = |mut idx: crate::model::Index| {
            idx.predicate = Some("active".to_string());
            idx
        };
        let mut before = create_test_table("users", vec![("email", "text", false, false)], vec![]);
        before.indexes = vec![
            partial(unnamed_email_index(true)),
            unnamed_email_index(false),
        ];
        let mut after = before.clone();
        after.indexes = vec![
            crate::model::Index {
                name: Some("users_email_key".to_string()),
                ..partial(unnamed_email_index(true))
            },
            partial(unnamed_email_index(false)),
        ];

        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        let index_diffs = &diff.modified_tables[0].index_diffs;
        assert_eq!(index_diffs.len(), 1, "{index_diffs:?}");
        assert_eq!(index_diffs[0].change_kind, ChangeKind::Modified);
        let (old, new) = (
            index_diffs[0].old_value.as_ref().unwrap(),
            index_diffs[0].new_value.as_ref().unwrap(),
        );
        assert!(!old.unique && !new.unique);
        assert_eq!(new.predicate.as_deref(), Some("active"));
    }

    #[test]
    fn unnamed_fks_sharing_a_key_are_all_diffed() {
        let before = create_test_table(
            "orders",
            vec![("user_id", "int", false, false)],
            vec![
                ("", vec!["user_id"], "users", vec!["id"]),
                ("", vec!["user_id"], "users", vec!["id"]),
            ],
        );
        let after = create_test_table(
            "orders",
            vec![("user_id", "int", false, false)],
            vec![("", vec!["user_id"], "users", vec!["id"])],
        );

        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        let kinds: Vec<ChangeKind> = diff.modified_tables[0]
            .fk_diffs
            .iter()
            .map(|fk| fk.change_kind)
            .collect();
        assert_eq!(kinds, vec![ChangeKind::Removed]);
    }

    #[test]
    fn index_predicate_literal_case_change_is_detected() {
        let mut before = create_test_table("t", vec![("status", "text", false, false)], vec![]);
        before.indexes = vec![crate::model::Index::from_columns(
            Some("idx_status".to_string()),
            vec!["status".to_string()],
            false,
        )];
        before.indexes[0].predicate = Some("status = 'Active'".to_string());
        let mut after = before.clone();
        after.indexes[0].predicate = Some("STATUS = 'active'".to_string());

        let diff = diff_schemas(
            &single_table_schema(before.clone()),
            &single_table_schema(after),
        );
        assert_eq!(diff.summary.indexes_changed, 1);

        // Keyword and unquoted identifier case alone is not a change.
        let mut after = before.clone();
        after.indexes[0].predicate = Some(" STATUS = 'Active' ".to_string());
        let diff = diff_schemas(&single_table_schema(before), &single_table_schema(after));
        assert!(diff.is_empty());
    }

    #[test]
    fn normalize_sql_case_keeps_quoted_text() {
        assert_eq!(
            normalize_sql_case(" WHERE \"Kind\" = 'It''s A' AND X IS NULL "),
            "where \"Kind\" = 'It''s A' and x is null"
        );
        assert_eq!(
            normalize_sql_case("S = $$Active$$ OR S = $t$It's$t$ OR N = $1"),
            "s = $$Active$$ or s = $t$It's$t$ or n = $1"
        );
    }

    mod normalize_sql_case_properties {
        use super::*;
        use proptest::prelude::*;
        use proptest::sample::select;

        /// A run of SQL text: bare words and operators, or a quoted literal or
        /// identifier whose content must survive normalization byte for byte.
        #[derive(Debug, Clone)]
        enum Segment {
            Bare(String),
            Quoted { quote: char, content: String },
            Dollar { tag: &'static str, content: String },
        }

        impl Segment {
            fn render(&self, bare: impl Fn(&str) -> String) -> String {
                match self {
                    Self::Bare(text) => bare(text),
                    // A doubled quote escapes the quote inside the literal.
                    Self::Quoted { quote, content } => {
                        let doubled = format!("{quote}{quote}");
                        format!("{quote}{}{quote}", content.replace(*quote, &doubled))
                    }
                    Self::Dollar { tag, content } => format!("${tag}${content}${tag}$"),
                }
            }
        }

        fn words(pool: &'static [&'static str]) -> impl Strategy<Value = String> {
            prop::collection::vec(select(pool), 1..4).prop_map(|words| words.concat())
        }

        fn segment() -> impl Strategy<Value = Segment> {
            // Bare text never holds a quote or a `$` other than a positional
            // parameter, which is not a dollar-quote tag.
            const BARE: &[&str] = &[
                "WHERE", "Status", " ", "=", "and", "x1", "(", ")", "ΣΑΣ", "İ", " $1 ",
            ];
            const CONTENT: &[&str] = &["Active", "It", "'", "\"", " ", "ÉÀ", "$", "", "x"];
            prop_oneof![
                3 => words(BARE).prop_map(Segment::Bare),
                2 => (select(&['\'', '"'][..]), words(CONTENT))
                    .prop_map(|(quote, content)| Segment::Quoted { quote, content }),
                1 => (select(&["", "t", "Tag"][..]), words(CONTENT))
                    .prop_map(|(tag, content)| Segment::Dollar { tag, content: content.replace('$', "") }),
            ]
        }

        fn render(segments: &[Segment], bare: impl Fn(&str) -> String + Copy) -> String {
            segments
                .iter()
                .map(|segment| segment.render(bare))
                .collect()
        }

        fn lowercase(text: &str) -> String {
            text.chars().flat_map(char::to_lowercase).collect()
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn folds_case_only_outside_quotes(segments in prop::collection::vec(segment(), 0..8)) {
                let sql = render(&segments, str::to_string);
                let expected = render(&segments, lowercase);
                prop_assert_eq!(normalize_sql_case(&sql), expected.trim());
                let shouted = render(&segments, str::to_uppercase);
                prop_assert_eq!(normalize_sql_case(&shouted), normalize_sql_case(&sql));
            }

            #[test]
            fn is_idempotent_and_total(text in "\\PC{0,40}") {
                let once = normalize_sql_case(&text);
                prop_assert_eq!(normalize_sql_case(&once), once);
            }
        }
    }
}
