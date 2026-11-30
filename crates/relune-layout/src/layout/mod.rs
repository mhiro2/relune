//! Main layout engine
//!
//! This module provides the main layout algorithm that combines
//! ranking, ordering, and coordinate assignment to produce
//! a positioned graph suitable for rendering.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{Level, debug, info, span};

use relune_core::config::MARKER_SAFE_RANK_GAP;
use relune_core::diagnostic::codes;
use relune_core::layout::{EdgeRoute, RouteStyle};
use relune_core::{
    CardDensity, Diagnostic, EdgeKind, LayoutAlgorithm, LayoutCompactionSpec, LayoutDirection,
    LayoutSpec, NodeKind, Schema,
};

use crate::focus::FocusExtractor;
use crate::graph::{CollapsedJoinTable, LayoutGraph, LayoutGraphBuilder, LayoutRequest};
use crate::order::order_nodes_within_layers;
use crate::rank::assign_ranks;

mod density;
mod edge_routing;
mod force;
mod groups;
mod hierarchical;
mod label_obstacles;
mod routing_debug;
mod spacing;
mod spatial;

use density::{DensityView, apply_density};
use edge_routing::route_edges_around;
use force::apply_force_layout;
use groups::{group_heading_rect, position_groups};
use hierarchical::{HierarchicalPlacement, RowAlignment, assign_coordinates};
use spacing::{fit_canvas_to_content, measure_node_sizes};

/// Default number of iterations for force-directed layout.
const fn default_force_iterations() -> usize {
    150
}

use crate::metrics::{GROUP_PADDING, GROUP_TOP_PADDING};

#[derive(Debug, Clone, Copy)]
pub(super) struct NodeSize {
    pub(super) width: f32,
    pub(super) height: f32,
    /// Columns the card leaves out at the chosen density.
    pub(super) omitted: Option<OmittedColumns>,
}

/// Configuration for layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutConfig {
    /// Origin X coordinate.
    pub origin_x: f32,
    /// Origin Y coordinate.
    pub origin_y: f32,
    /// Horizontal spacing between nodes.
    pub horizontal_spacing: f32,
    /// Vertical spacing between nodes.
    pub vertical_spacing: f32,
    /// Node width.
    pub node_width: f32,
    /// Clearance kept around each node when force-directed layout pushes
    /// overlapping nodes apart. Card size comes from the shared row metrics.
    pub node_padding: f32,
    /// Layout direction.
    pub direction: LayoutDirection,
    /// Edge rendering style.
    pub edge_style: RouteStyle,
    /// Columns each card lists. `None` lists every column unless the schema
    /// is past the compaction limit, where cards fall back to the overview.
    #[serde(default)]
    pub density: Option<CardDensity>,
    /// Layout mode (hierarchical or force-directed).
    #[serde(default)]
    pub mode: LayoutAlgorithm,
    /// Number of iterations for force-directed layout.
    #[serde(default = "default_force_iterations")]
    pub force_iterations: usize,
    /// Automatic compaction settings for large schemas.
    #[serde(default)]
    pub compaction: LayoutCompactionSpec,
    /// When true, spacing is automatically adjusted based on graph density.
    #[serde(default)]
    pub auto_tune_spacing: bool,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            origin_x: 56.0,
            origin_y: 56.0,
            horizontal_spacing: 320.0,
            vertical_spacing: 160.0,
            node_width: 260.0,
            node_padding: 8.0,
            direction: LayoutDirection::TopToBottom,
            edge_style: RouteStyle::Orthogonal,
            density: None,
            mode: LayoutAlgorithm::default(),
            force_iterations: default_force_iterations(),
            compaction: LayoutCompactionSpec::default(),
            auto_tune_spacing: true,
        }
    }
}

impl LayoutConfig {
    /// Validates that numeric settings are finite and internally consistent.
    pub fn validate(&self) -> Result<(), LayoutConfigValidationError> {
        let mut issues = Vec::new();

        validate_finite("origin_x", self.origin_x, &mut issues);
        validate_finite("origin_y", self.origin_y, &mut issues);
        validate_positive("horizontal_spacing", self.horizontal_spacing, &mut issues);
        validate_positive("vertical_spacing", self.vertical_spacing, &mut issues);
        validate_positive("node_width", self.node_width, &mut issues);
        validate_non_negative("node_padding", self.node_padding, &mut issues);
        validate_positive(
            "compaction.min_horizontal_spacing",
            self.compaction.min_horizontal_spacing,
            &mut issues,
        );
        validate_positive(
            "compaction.min_vertical_spacing",
            self.compaction.min_vertical_spacing,
            &mut issues,
        );
        validate_positive(
            "compaction.min_node_width",
            self.compaction.min_node_width,
            &mut issues,
        );
        validate_non_negative(
            "compaction.min_node_padding",
            self.compaction.min_node_padding,
            &mut issues,
        );

        if self.force_iterations == 0 {
            issues.push("force_iterations must be greater than 0".to_string());
        }

        validate_upper_bound(
            "compaction.min_horizontal_spacing",
            self.compaction.min_horizontal_spacing,
            "horizontal_spacing",
            self.horizontal_spacing,
            &mut issues,
        );
        validate_upper_bound(
            "compaction.min_vertical_spacing",
            self.compaction.min_vertical_spacing,
            "vertical_spacing",
            self.vertical_spacing,
            &mut issues,
        );
        validate_upper_bound(
            "compaction.min_node_width",
            self.compaction.min_node_width,
            "node_width",
            self.node_width,
            &mut issues,
        );
        validate_upper_bound(
            "compaction.min_node_padding",
            self.compaction.min_node_padding,
            "node_padding",
            self.node_padding,
            &mut issues,
        );

        if issues.is_empty() {
            Ok(())
        } else {
            Err(LayoutConfigValidationError::new(&issues))
        }
    }
}

impl From<&LayoutSpec> for LayoutConfig {
    fn from(spec: &LayoutSpec) -> Self {
        Self {
            mode: spec.algorithm,
            edge_style: spec.edge_style,
            horizontal_spacing: spec.horizontal_spacing,
            vertical_spacing: spec.vertical_spacing,
            direction: spec.direction,
            force_iterations: spec.force_iterations,
            compaction: spec.compaction.clone(),
            auto_tune_spacing: spec.auto_tune_spacing,
            density: spec.density,
            ..Default::default()
        }
    }
}

fn validate_finite(field: &'static str, value: f32, issues: &mut Vec<String>) {
    if !value.is_finite() {
        issues.push(format!("{field} must be finite, got {value}"));
    }
}

fn validate_positive(field: &'static str, value: f32, issues: &mut Vec<String>) {
    validate_finite(field, value, issues);
    if value <= 0.0 {
        issues.push(format!("{field} must be greater than 0, got {value}"));
    }
}

fn validate_non_negative(field: &'static str, value: f32, issues: &mut Vec<String>) {
    validate_finite(field, value, issues);
    if value < 0.0 {
        issues.push(format!("{field} must be at least 0, got {value}"));
    }
}

fn validate_upper_bound(
    minimum_field: &'static str,
    minimum_value: f32,
    base_field: &'static str,
    base_value: f32,
    issues: &mut Vec<String>,
) {
    if minimum_value > base_value {
        issues.push(format!(
            "{minimum_field} must be less than or equal to {base_field}, got {minimum_value} > {base_value}"
        ));
    }
}

/// Compacted layout configuration values computed based on graph size.
#[derive(Debug, Clone)]
pub struct CompactedConfig {
    /// Compacted horizontal spacing.
    pub horizontal_spacing: f32,
    /// Compacted vertical spacing.
    pub vertical_spacing: f32,
    /// Compacted node width.
    pub node_width: f32,
    /// Compacted clearance kept around each node in force-directed layout.
    pub node_padding: f32,
}

impl LayoutConfig {
    /// Compute compacted configuration values based on the number of nodes.
    ///
    /// When the node count exceeds `compaction.threshold`, this method returns
    /// reduced spacing and sizing values to create a more compact layout.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn compute_compacted_config(&self, node_count: usize) -> CompactedConfig {
        if self.compaction.threshold > 0 && node_count > self.compaction.threshold {
            // Calculate compaction factor based on how much we exceed the threshold.
            // The min_* floors below already prevent runaway shrinkage, so the
            // excess_ratio itself does not need to saturate.
            let excess_ratio = node_count as f32 / self.compaction.threshold as f32;
            let compaction_factor = 1.0 / excess_ratio;

            // Apply compaction with minimum bounds to maintain readability
            CompactedConfig {
                horizontal_spacing: (self.horizontal_spacing * compaction_factor)
                    .max(self.compaction.min_horizontal_spacing),
                vertical_spacing: (self.vertical_spacing * compaction_factor)
                    .max(self.compaction.min_vertical_spacing),
                node_width: (self.node_width * compaction_factor)
                    .max(self.compaction.min_node_width),
                node_padding: (self.node_padding * compaction_factor)
                    .max(self.compaction.min_node_padding),
            }
        } else {
            CompactedConfig {
                horizontal_spacing: self.horizontal_spacing,
                vertical_spacing: self.vertical_spacing,
                node_width: self.node_width,
                node_padding: self.node_padding,
            }
        }
    }

    /// Card density for a graph of `node_count` nodes.
    ///
    /// An explicit density always wins. Otherwise cards list every column,
    /// falling back to the overview once the node count passes
    /// `compaction.threshold * compaction.hide_columns_threshold_multiplier`.
    #[must_use]
    pub fn effective_density(&self, node_count: usize) -> CardDensity {
        self.density.unwrap_or_else(|| {
            if self.density_falls_back(node_count) {
                CardDensity::Overview
            } else {
                CardDensity::Full
            }
        })
    }

    /// Info diagnostic explaining that cards fell back to the overview
    /// because the schema is large and no density was chosen, so the switch
    /// is never silent. `None` when the chosen or default density applies.
    #[must_use]
    pub fn density_fallback_notice(&self, node_count: usize) -> Option<Diagnostic> {
        (self.density.is_none() && self.density_falls_back(node_count)).then(|| {
            Diagnostic::info(
                codes::layout_density_fallback(),
                format!(
                    "{node_count} objects exceed the overview limit of {}, so cards show headers only; \
                     set the density to keys or full (--density or the `density` config key) \
                     to list columns",
                    self.density_fallback_limit()
                ),
            )
        })
    }

    const fn density_fallback_limit(&self) -> usize {
        self.compaction
            .threshold
            .saturating_mul(self.compaction.hide_columns_threshold_multiplier)
    }

    const fn density_falls_back(&self, node_count: usize) -> bool {
        let limit = self.density_fallback_limit();
        limit > 0 && node_count > limit
    }

    /// Check if compact mode should be enabled based on node count.
    #[must_use]
    pub const fn should_compact(&self, node_count: usize) -> bool {
        self.compaction.threshold > 0 && node_count > self.compaction.threshold
    }

    /// Auto-tune spacing based on node count and edge density.
    ///
    /// This adjusts `horizontal_spacing` and `vertical_spacing` so that
    /// small schemas stay roomy, medium schemas stay balanced, and large /
    /// dense schemas compress proportionally without exceeding screen real-estate.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn auto_tuned(mut self, node_count: usize, edge_count: usize) -> Self {
        if node_count == 0 {
            return self;
        }

        // Density = edges per node.  A linear chain has density ~1, a
        // fully-connected graph approaches N-1.
        let density = edge_count as f32 / node_count as f32;

        // --- Node-count factor: reduce spacing as graph grows. ---
        let count_factor = match node_count {
            0..=6 => 1.0,
            7..=15 => 0.9,
            16..=30 => 0.8,
            31..=60 => 0.7,
            _ => 0.6,
        };

        // --- Density factor: denser graphs need more room for edges. ---
        // The clamp keeps the curve continuous at density=2.0 (the lower
        // bound of 1.0 holds until density>2.5, then climbs to a 1.2× cap).
        let density_factor = if density <= 1.0 {
            0.9
        } else {
            (density * 0.4).clamp(1.0, 1.2)
        };

        let combined = count_factor * density_factor;

        self.horizontal_spacing =
            (self.horizontal_spacing * combined).max(self.compaction.min_horizontal_spacing);
        // Auto-tuning never squeezes ranks below the gap that fits a marker
        // at each end of a line and its label, unless the spacing asked for
        // is already tighter; compaction handles large schemas separately.
        let marker_floor = self.vertical_spacing.min(MARKER_SAFE_RANK_GAP);
        self.vertical_spacing = (self.vertical_spacing * combined)
            .max(self.compaction.min_vertical_spacing)
            .max(marker_floor);

        self
    }
}

/// Validation error for an invalid layout configuration.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("invalid layout config: {message}")]
pub struct LayoutConfigValidationError {
    message: String,
}

impl LayoutConfigValidationError {
    fn new(issues: &[String]) -> Self {
        Self {
            message: issues.join("; "),
        }
    }
}

/// Error during layout.
#[derive(Debug, Error)]
pub enum LayoutError {
    /// Error occurred during focus extraction.
    #[error("focus extraction failed: {0}")]
    Focus(#[from] crate::focus::FocusError),

    /// Layout configuration failed validation.
    #[error(transparent)]
    InvalidConfig(#[from] LayoutConfigValidationError),

    /// Coordinate assignment left a node without a position.
    #[error("coordinate assignment did not produce a position for node {node_id}")]
    MissingNodePosition {
        /// Stable node identifier.
        node_id: String,
    },

    /// Edge routing could not find a required graph component.
    #[error("edge routing invariant violated for edge {from} -> {to}: {detail}")]
    RoutingInvariant {
        /// Source node identifier.
        from: String,
        /// Target node identifier.
        to: String,
        /// Human-readable detail.
        detail: &'static str,
    },
}

/// A positioned node ready for rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedNode {
    /// Stable ID of the table.
    pub id: String,
    /// Display label.
    pub label: String,
    /// Node kind.
    pub kind: NodeKind,
    /// Columns the card lists, in table order.
    pub columns: Vec<PositionedColumn>,
    /// Columns the card leaves out at the chosen density; `None` when it
    /// lists every column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<OmittedColumns>,
    /// X coordinate (top-left corner).
    pub x: f32,
    /// Y coordinate (top-left corner).
    pub y: f32,
    /// Node width.
    pub width: f32,
    /// Node height.
    pub height: f32,
    /// Whether this is a join table candidate.
    pub is_join_table_candidate: bool,
    /// Whether this node has a self-loop.
    pub has_self_loop: bool,
    /// Group index (if grouped).
    pub group_index: Option<usize>,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if requires &T
impl PositionedNode {
    /// Columns counted by the card's closing `+N columns` row, if it has one.
    #[must_use]
    pub fn counted_omitted_columns(&self) -> Option<usize> {
        self.omitted.and_then(OmittedColumns::row_count)
    }

    /// Whether the card draws any rows below its header.
    #[must_use]
    pub fn has_rows(&self) -> bool {
        !self.columns.is_empty() || self.counted_omitted_columns().is_some()
    }
}

/// Columns a card leaves out at its density.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmittedColumns {
    /// Number of columns left out.
    pub count: usize,
    /// Primary key columns among them, so tooltips can still count keys.
    pub primary_keys: usize,
    /// Whether the card ends with a `+N columns` row. Overview cards are a
    /// header alone; any other card that leaves columns out counts them.
    pub counted_row: bool,
}

impl OmittedColumns {
    /// Columns the closing `+N columns` row counts, or `None` when the card
    /// has no such row.
    #[must_use]
    pub const fn row_count(self) -> Option<usize> {
        if self.counted_row {
            Some(self.count)
        } else {
            None
        }
    }
}

/// Shared flag set for rendered columns.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ColumnRelationFlags {
    /// Whether this column is part of the primary key.
    pub is_primary_key: bool,
    /// Whether this column participates in a foreign key.
    #[serde(default)]
    pub is_foreign_key: bool,
    /// Whether this column appears in an index.
    #[serde(default)]
    pub is_indexed: bool,
}

/// Shared flag set for rendered columns.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ColumnFlags {
    /// Whether the column can be null.
    pub nullable: bool,
    /// Relationship and index markers.
    #[serde(flatten)]
    pub relation: ColumnRelationFlags,
}

/// Column information for positioned nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedColumn {
    /// Column name.
    pub name: String,
    /// Column data type.
    pub data_type: String,
    /// Type the column had before a diff changed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_data_type: Option<String>,
    /// Boolean render flags flattened for stable serialized output.
    #[serde(flatten)]
    pub flags: ColumnFlags,
}

/// A positioned edge ready for rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedEdge {
    /// Source table ID.
    pub from: String,
    /// Target table ID.
    pub to: String,
    /// Edge label (FK name or columns).
    pub label: String,
    /// Edge kind.
    pub kind: EdgeKind,
    /// Route information.
    pub route: EdgeRoute,
    /// Whether this is a self-loop.
    pub is_self_loop: bool,
    /// Whether the FK columns are nullable.
    pub nullable: bool,
    /// Cardinality at the target endpoint.
    pub target_cardinality: relune_core::layout::Cardinality,
    /// The FK column names on the source table.
    pub from_columns: Vec<String>,
    /// The referenced column names on the target table.
    pub to_columns: Vec<String>,
    /// Whether this edge represents a collapsed join table (many-to-many relationship).
    #[serde(default)]
    pub is_collapsed_join: bool,
    /// If this is a collapsed join edge, contains information about the join table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collapsed_join_table: Option<CollapsedJoinTable>,
    /// X coordinate for the edge label.
    pub label_x: f32,
    /// Y coordinate for the edge label.
    pub label_y: f32,
    /// Optional routing metadata exposed by `layout-json` for debugging and comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_debug: Option<PositionedEdgeRoutingDebug>,
}

/// A fully positioned graph ready for rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedGraph {
    /// Positioned nodes.
    pub nodes: Vec<PositionedNode>,
    /// Positioned edges.
    pub edges: Vec<PositionedEdge>,
    /// Group information.
    pub groups: Vec<PositionedGroup>,
    /// Total width of the graph.
    pub width: f32,
    /// Total height of the graph.
    pub height: f32,
    /// Optional graph-level routing diagnostics exposed by `layout-json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_debug: Option<PositionedGraphRoutingDebug>,
}

/// Debug metadata for one routed edge in `layout-json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedEdgeRoutingDebug {
    /// Chosen source-side attachment policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_side: Option<String>,
    /// Chosen target-side attachment policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_side: Option<String>,
    /// Zero-based source-side slot index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_slot_index: Option<usize>,
    /// Total slot count on the source side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_slot_count: Option<usize>,
    /// Zero-based target-side slot index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_slot_index: Option<usize>,
    /// Total slot count on the target side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_slot_count: Option<usize>,
    /// Column-aware row offset applied on the source side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_row_offset: Option<f32>,
    /// Column-aware row offset applied on the target side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_row_offset: Option<f32>,
    /// Channel axis chosen by obstacle-aware routing when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_axis: Option<String>,
    /// Channel coordinate chosen by obstacle-aware routing when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_coordinate: Option<f32>,
    /// Whether this edge contributed to the non-self-loop detour activation count.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detour_activation_counted: bool,
    /// Self-loop radius offset when the edge is routed as a loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_loop_radius_offset: Option<f32>,
}

/// Graph-level routing diagnostics emitted with `layout-json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedGraphRoutingDebug {
    /// Number of non-self-loop edges whose final backbone still intersects padded obstacles.
    pub non_self_loop_detour_activations: usize,
    /// Number of edges that fell back to simple backbone routing because no obstacle-aware
    /// channel candidate satisfied hard constraints.
    pub channel_fallback_activations: usize,
}

/// A positioned group for rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionedGroup {
    /// Group identifier.
    pub id: String,
    /// Group label.
    pub label: String,
    /// X coordinate (top-left corner).
    pub x: f32,
    /// Y coordinate (top-left corner).
    pub y: f32,
    /// Group width.
    pub width: f32,
    /// Group height.
    pub height: f32,
}

/// Build a positioned layout from a schema with default configuration.
pub fn build_layout(schema: &Schema) -> Result<PositionedGraph, LayoutError> {
    build_layout_with_config(schema, &LayoutRequest::default(), &LayoutConfig::default())
}

/// Build a positioned layout from a schema with custom configuration.
pub fn build_layout_with_config(
    schema: &Schema,
    request: &LayoutRequest,
    config: &LayoutConfig,
) -> Result<PositionedGraph, LayoutError> {
    let span = span!(Level::INFO, "build_layout");
    let _enter = span.enter();

    info!("Building layout for {} tables", schema.tables.len());

    let mut graph = LayoutGraphBuilder::new()
        .filter(request.filter.clone())
        .grouping(request.grouping)
        .collapse_join_tables(request.collapse_join_tables)
        .build(schema);

    debug!(
        "Built graph with {} nodes and {} edges",
        graph.nodes.len(),
        graph.edges.len()
    );

    if let Some(ref focus) = request.focus {
        let extractor = FocusExtractor;
        graph = extractor.extract(&graph, focus)?;
        debug!("Applied focus, resulting in {} nodes", graph.nodes.len());
    }

    build_layout_from_graph_with_config(&graph, config)
}

/// Build a positioned layout from a precomputed graph.
pub fn build_layout_from_graph_with_config(
    graph: &LayoutGraph,
    config: &LayoutConfig,
) -> Result<PositionedGraph, LayoutError> {
    config.validate()?;

    // Step 2a: Auto-tune spacing based on graph density before compaction.
    let tuned_config = if config.auto_tune_spacing {
        config
            .clone()
            .auto_tuned(graph.nodes.len(), graph.edges.len())
    } else {
        config.clone()
    };

    // Step 2b: Compute compacted config based on graph size and apply if needed
    let compacted = tuned_config.compute_compacted_config(graph.nodes.len());
    let effective_config = if tuned_config.should_compact(graph.nodes.len()) {
        info!(
            "Large schema detected ({} nodes > {} threshold), applying compact mode",
            graph.nodes.len(),
            tuned_config.compaction.threshold
        );
        LayoutConfig {
            horizontal_spacing: compacted.horizontal_spacing,
            vertical_spacing: compacted.vertical_spacing,
            node_width: compacted.node_width,
            node_padding: compacted.node_padding,
            ..tuned_config
        }
    } else {
        tuned_config
    };

    let density = effective_config.effective_density(graph.nodes.len());
    debug!("Laying out cards at {density:?} density");
    let DensityView { graph, omitted } = apply_density(graph, density);
    let graph = graph.as_ref();

    // Step 3: Assign coordinates based on layout mode
    let node_sizes = measure_node_sizes(graph, &omitted, &effective_config);
    let ranks = assign_ranks(graph);
    debug!("Assigned {} ranks", ranks.num_ranks);
    let ordered_nodes = order_nodes_within_layers(graph, &ranks);
    let placement = match effective_config.mode {
        LayoutAlgorithm::Hierarchical => assign_coordinates(
            graph,
            &ranks.node_rank,
            &ordered_nodes,
            &effective_config,
            &node_sizes,
            RowAlignment::Neighbors,
        )?,
        // Force-directed mode seeds the simulation from the hierarchical
        // placement for directional guidance.
        LayoutAlgorithm::ForceDirected => apply_force_layout(
            graph,
            &ranks.node_rank,
            &effective_config,
            &node_sizes,
            &ordered_nodes,
        )?,
    };
    let HierarchicalPlacement {
        nodes: positioned_nodes,
        width,
        height,
        node_rows,
    } = placement;

    // Step 4: Position groups, whose headings lines and labels must avoid
    let mut positioned_groups = position_groups(&graph.groups, &positioned_nodes);
    let headings: Vec<_> = positioned_groups
        .iter()
        .filter_map(group_heading_rect)
        .collect();

    // Step 5: Route edges
    let (positioned_edges, routing_diagnostics) = route_edges_around(
        graph,
        &positioned_nodes,
        &effective_config,
        Some(&node_rows),
        &headings,
    )?;

    // Fit the canvas to routes and labels so nothing is clipped.
    let mut positioned_nodes = positioned_nodes;
    let mut positioned_edges = positioned_edges;
    let (width, height) = fit_canvas_to_content(
        width,
        height,
        &mut positioned_nodes,
        &mut positioned_edges,
        &mut positioned_groups,
    );

    info!("Layout complete: {}x{} pixels", width, height);

    Ok(PositionedGraph {
        nodes: positioned_nodes,
        edges: positioned_edges,
        groups: positioned_groups,
        width,
        height,
        routing_debug: Some(PositionedGraphRoutingDebug {
            non_self_loop_detour_activations: routing_diagnostics.non_self_loop_detour_activations,
            channel_fallback_activations: routing_diagnostics.channel_fallback_activations,
        }),
    })
}

#[cfg(test)]
mod tests;
