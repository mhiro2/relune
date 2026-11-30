//! Obstacles that edge labels are placed among.
//!
//! Label placement scores each candidate spot by how much it overlaps
//! `hard` obstacles (cards, group headings, endpoint markers, other labels)
//! and `soft` ones (other edges' lines). [`LabelObstacles`] abstracts where
//! those come from: a plain slice for one-off placement, or a
//! [`LabelObstacleIndex`] shared by every edge during label relaxation.

use crate::route::Rect;

use super::spatial::{BBox, SpatialGrid};

/// Cell size of the label obstacle grids, close to a label's height so a
/// query only visits obstacles right around the candidate spot.
const LABEL_GRID_CELL_SIZE: f32 = 64.0;

/// Area by which `label`, grown by `margin`, overlaps `obstacle`.
pub(super) fn rect_overlap_area(label: Rect, obstacle: &Rect, margin: f32) -> f32 {
    let overlap_w = (label.x + label.w + margin).min(obstacle.x + obstacle.w)
        - (label.x - margin).max(obstacle.x);
    let overlap_h = (label.y + label.h + margin).min(obstacle.y + obstacle.h)
        - (label.y - margin).max(obstacle.y);
    overlap_w.max(0.0) * overlap_h.max(0.0)
}

/// Total area by which `label`, grown by `margin`, overlaps `obstacles`.
pub(super) fn overlap_area(label: Rect, obstacles: &[Rect], margin: f32) -> f32 {
    obstacles
        .iter()
        .map(|obstacle| rect_overlap_area(label, obstacle, margin))
        .sum()
}

/// Source of the obstacles a label is placed among.
pub(super) trait LabelObstacles {
    /// Overlap of `label` with the hard obstacles (each grown by `margin`)
    /// and with the soft ones.
    fn overlap(&mut self, label: Rect, margin: f32) -> (f32, f32);

    /// Every hard and soft obstacle that a label nudged around `center` may
    /// touch.
    fn near(&self, center: (f32, f32)) -> Vec<Rect>;
}

/// Obstacles given as plain slices.
pub(super) struct SliceObstacles<'a> {
    pub(super) hard: &'a [Rect],
    pub(super) soft: &'a [Rect],
}

impl LabelObstacles for SliceObstacles<'_> {
    fn overlap(&mut self, label: Rect, margin: f32) -> (f32, f32) {
        (
            overlap_area(label, self.hard, margin),
            overlap_area(label, self.soft, 0.0),
        )
    }

    fn near(&self, _center: (f32, f32)) -> Vec<Rect> {
        let mut all = self.hard.to_vec();
        all.extend_from_slice(self.soft);
        all
    }
}

/// A card or fixed obstacle, or an endpoint marker of an edge.
struct StaticObstacle {
    rect: Rect,
    /// Edge the marker belongs to; `None` for cards and fixed obstacles.
    owner: Option<usize>,
    /// Position among the cards, or among its edge's markers.
    position: usize,
}

/// A sample of an edge's line.
struct LineObstacle {
    rect: Rect,
    owner: usize,
}

/// Spatial index over every label obstacle of a routed diagram, shared by
/// all edges during label relaxation. Cards, markers, and line samples are
/// fixed; labels move as relaxation places them.
pub(super) struct LabelObstacleIndex {
    statics: Vec<StaticObstacle>,
    static_grid: SpatialGrid,
    lines: Vec<LineObstacle>,
    line_grid: SpatialGrid,
    labels: Vec<Rect>,
    label_grid: SpatialGrid,
}

impl LabelObstacleIndex {
    /// Indexes `nodes` (cards, then fixed obstacles), each edge's endpoint
    /// `markers` and sampled `lines`, and the current `labels`, all indexed
    /// by edge.
    pub(super) fn new(
        nodes: &[Rect],
        markers: &[Vec<Rect>],
        lines: &[Vec<Rect>],
        labels: Vec<Rect>,
    ) -> Self {
        let node_obstacles = nodes
            .iter()
            .enumerate()
            .map(|(position, &rect)| StaticObstacle {
                rect,
                owner: None,
                position,
            });
        let marker_obstacles = markers.iter().enumerate().flat_map(|(owner, rects)| {
            rects
                .iter()
                .enumerate()
                .map(move |(position, &rect)| StaticObstacle {
                    rect,
                    owner: Some(owner),
                    position,
                })
        });
        let statics: Vec<StaticObstacle> = node_obstacles.chain(marker_obstacles).collect();
        let lines: Vec<LineObstacle> = lines
            .iter()
            .enumerate()
            .flat_map(|(owner, rects)| rects.iter().map(move |&rect| LineObstacle { rect, owner }))
            .collect();

        let grid_of = |rects: &mut dyn Iterator<Item = Rect>| {
            let mut grid = SpatialGrid::new(LABEL_GRID_CELL_SIZE);
            for (index, rect) in rects.enumerate() {
                grid.insert(index, &BBox::from_rect(&rect));
            }
            grid
        };
        let static_grid = grid_of(&mut statics.iter().map(|obstacle| obstacle.rect));
        let line_grid = grid_of(&mut lines.iter().map(|obstacle| obstacle.rect));
        let label_grid = grid_of(&mut labels.iter().copied());
        Self {
            statics,
            static_grid,
            lines,
            line_grid,
            labels,
            label_grid,
        }
    }

    /// Moves `edge`'s label to `rect`.
    pub(super) fn move_label(&mut self, edge: usize, rect: Rect) {
        self.label_grid
            .remove(edge, &BBox::from_rect(&self.labels[edge]));
        self.label_grid.insert(edge, &BBox::from_rect(&rect));
        self.labels[edge] = rect;
    }

    /// The obstacles `edge`'s label is placed among: every card, marker,
    /// and other label as hard obstacles, and other edges' lines as soft
    /// ones. `reach` bounds how far from a candidate spot the perpendicular
    /// fallback may move the label.
    pub(super) const fn for_edge(&self, edge: usize, reach: f32) -> EdgeLabelObstacles<'_> {
        EdgeLabelObstacles {
            index: self,
            edge,
            reach,
            candidates: Vec::new(),
            hard_overlaps: Vec::new(),
            line_overlaps: Vec::new(),
        }
    }
}

/// Sort key that orders hard obstacles as cards (and fixed obstacles),
/// then the edge's own markers, then each other edge's label followed by
/// its markers.
type HardKey = (u8, usize, usize);

/// [`LabelObstacles`] of one edge, backed by a [`LabelObstacleIndex`].
///
/// Overlap areas are summed in the order of the hard key and of the line
/// samples, the order the obstacles had when each edge gathered them into
/// lists, so every sum and therefore every placement stays bit-identical.
/// Obstacles that do not overlap add exactly zero and are skipped.
pub(super) struct EdgeLabelObstacles<'a> {
    index: &'a LabelObstacleIndex,
    edge: usize,
    reach: f32,
    candidates: Vec<usize>,
    hard_overlaps: Vec<(HardKey, f32)>,
    line_overlaps: Vec<(usize, f32)>,
}

impl EdgeLabelObstacles<'_> {
    fn collect(&mut self, grid: &SpatialGrid, bbox: &BBox) {
        self.candidates.clear();
        grid.collect(bbox, &mut self.candidates);
    }
}

/// Sums `overlaps` in key order. An obstacle spanning several grid cells was
/// collected once per cell, so duplicates are dropped. Each grid cell lists
/// its obstacles in ascending order, so the input is a few sorted runs that a
/// stable sort merges in near-linear time.
fn sum_in_key_order<K: Ord + Copy>(overlaps: &mut Vec<(K, f32)>) -> f32 {
    overlaps.sort_by_key(|&(key, _)| key);
    overlaps.dedup_by_key(|&mut (key, _)| key);
    // Adding 0.0 turns the empty sum's -0.0 into 0.0, so a spot reads as
    // clear the same way whether or not obstacles were nearby.
    overlaps.iter().map(|&(_, area)| area).sum::<f32>() + 0.0
}

impl LabelObstacles for EdgeLabelObstacles<'_> {
    fn overlap(&mut self, label: Rect, margin: f32) -> (f32, f32) {
        let index = self.index;
        let edge = self.edge;
        let hard_bbox = BBox::from_rect(&label).expanded(margin);

        self.hard_overlaps.clear();
        self.collect(&index.static_grid, &hard_bbox);
        for &candidate in &self.candidates {
            let obstacle = &index.statics[candidate];
            let area = rect_overlap_area(label, &obstacle.rect, margin);
            if area > 0.0 {
                let key = match obstacle.owner {
                    None => (0, obstacle.position, 0),
                    Some(owner) if owner == edge => (1, 0, obstacle.position),
                    Some(owner) => (2, owner, 1 + obstacle.position),
                };
                self.hard_overlaps.push((key, area));
            }
        }
        self.collect(&index.label_grid, &hard_bbox);
        for &other in &self.candidates {
            if other == edge {
                continue;
            }
            let area = rect_overlap_area(label, &index.labels[other], margin);
            if area > 0.0 {
                self.hard_overlaps.push(((2, other, 0), area));
            }
        }
        let hard = sum_in_key_order(&mut self.hard_overlaps);

        self.line_overlaps.clear();
        self.collect(&index.line_grid, &BBox::from_rect(&label));
        for &sample in &self.candidates {
            let obstacle = &index.lines[sample];
            if obstacle.owner == edge {
                continue;
            }
            let area = rect_overlap_area(label, &obstacle.rect, 0.0);
            if area > 0.0 {
                self.line_overlaps.push((sample, area));
            }
        }
        let soft = sum_in_key_order(&mut self.line_overlaps);

        (hard, soft)
    }

    fn near(&self, center: (f32, f32)) -> Vec<Rect> {
        let index = self.index;
        let bbox = BBox::from_points(&[center]).expanded(self.reach);
        let mut candidates = Vec::new();
        let mut near = Vec::new();

        index.static_grid.collect(&bbox, &mut candidates);
        candidates.sort_unstable();
        candidates.dedup();
        near.extend(candidates.iter().map(|&i| index.statics[i].rect));

        candidates.clear();
        index.label_grid.collect(&bbox, &mut candidates);
        candidates.sort_unstable();
        candidates.dedup();
        near.extend(
            candidates
                .iter()
                .filter(|&&other| other != self.edge)
                .map(|&other| index.labels[other]),
        );

        candidates.clear();
        index.line_grid.collect(&bbox, &mut candidates);
        candidates.sort_unstable();
        candidates.dedup();
        near.extend(
            candidates
                .iter()
                .map(|&sample| &index.lines[sample])
                .filter(|obstacle| obstacle.owner != self.edge)
                .map(|obstacle| obstacle.rect),
        );
        near
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    /// Overlaps the indexed obstacles of `edge` must equal the overlaps of
    /// the lists relaxation used to build for it.
    #[test]
    fn indexed_overlap_matches_obstacle_lists() {
        let nodes = vec![rect(0.0, 0.0, 200.0, 80.0), rect(300.0, 0.0, 200.0, 80.0)];
        let markers = vec![
            vec![rect(190.0, 90.0, 28.0, 30.0)],
            vec![rect(290.0, 90.0, 28.0, 30.0), rect(40.0, 90.0, 28.0, 30.0)],
        ];
        let lines = vec![
            vec![
                rect(100.0, 100.0, 14.0, 14.0),
                rect(124.0, 100.0, 14.0, 14.0),
            ],
            vec![
                rect(110.0, 104.0, 14.0, 14.0),
                rect(400.0, 100.0, 14.0, 14.0),
            ],
        ];
        let labels = vec![rect(90.0, 95.0, 60.0, 20.0), rect(120.0, 98.0, 60.0, 20.0)];
        let index = LabelObstacleIndex::new(&nodes, &markers, &lines, labels.clone());

        for edge in 0..2 {
            let other = 1 - edge;
            let mut hard = nodes.clone();
            hard.extend_from_slice(&markers[edge]);
            hard.push(labels[other]);
            hard.extend_from_slice(&markers[other]);
            let soft = lines[other].clone();
            let mut listed = SliceObstacles {
                hard: &hard,
                soft: &soft,
            };
            let mut indexed = index.for_edge(edge, 120.0);
            for x in (0..400).step_by(7) {
                #[allow(clippy::cast_precision_loss)]
                let label = rect(x as f32, 96.0, 60.0, 20.0);
                assert_eq!(
                    indexed.overlap(label, 4.0),
                    listed.overlap(label, 4.0),
                    "edge {edge} label at x = {x}"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::float_cmp)] // Areas of integer-sized rects are exact.
    fn moved_label_overlaps_at_its_new_spot_only() {
        let mut index = LabelObstacleIndex::new(
            &[],
            &[vec![], vec![]],
            &[vec![], vec![]],
            vec![rect(0.0, 0.0, 40.0, 20.0), rect(500.0, 0.0, 40.0, 20.0)],
        );
        index.move_label(0, rect(200.0, 0.0, 40.0, 20.0));

        let mut obstacles = index.for_edge(1, 0.0);
        assert_eq!(obstacles.overlap(rect(0.0, 0.0, 40.0, 20.0), 0.0).0, 0.0);
        assert_eq!(
            obstacles.overlap(rect(210.0, 0.0, 40.0, 20.0), 0.0).0,
            30.0 * 20.0
        );
    }

    #[test]
    fn near_excludes_the_edges_own_label_and_line() {
        let index = LabelObstacleIndex::new(
            &[rect(0.0, 0.0, 10.0, 10.0)],
            &[vec![rect(5.0, 5.0, 4.0, 4.0)], vec![]],
            &[
                vec![rect(1.0, 1.0, 2.0, 2.0)],
                vec![rect(2.0, 2.0, 2.0, 2.0)],
            ],
            vec![rect(0.0, 0.0, 8.0, 8.0), rect(3.0, 3.0, 8.0, 8.0)],
        );

        let near: Vec<(f32, f32, f32, f32)> = index
            .for_edge(0, 50.0)
            .near((5.0, 5.0))
            .into_iter()
            .map(|r| (r.x, r.y, r.w, r.h))
            .collect();

        assert_eq!(
            near,
            vec![
                (0.0, 0.0, 10.0, 10.0),
                (5.0, 5.0, 4.0, 4.0),
                (3.0, 3.0, 8.0, 8.0),
                (2.0, 2.0, 2.0, 2.0),
            ]
        );
    }
}
