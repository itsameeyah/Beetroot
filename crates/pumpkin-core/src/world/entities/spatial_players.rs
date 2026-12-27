//! Per-tick spatial player grid for O(local players) distance and radius queries.

use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::world::chunker::is_within_chebyshev_distance;
use pumpkin_util::GameMode;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;
use std::sync::Arc;

/// 2-chunk (32-block) fine cell shift: `block_coord >> 5 == chunk_coord >> 1`.
const FINE_BLOCK_SHIFT: i32 = 5;
const FINE_CHUNK_SHIFT: i32 = 1;
const FINE_RADIUS: f64 = 32.0;
const FINE_RADIUS_SQ: f64 = FINE_RADIUS * FINE_RADIUS;
const FINE_MAX_CHUNK_RADIUS: i32 = 1;

/// 8-chunk (128-block) coarse cell shift: `block_coord >> 7 == chunk_coord >> 3`.
const COARSE_BLOCK_SHIFT: i32 = 7;
const COARSE_CHUNK_SHIFT: i32 = 3;
const COARSE_RADIUS: f64 = 128.0;
const COARSE_RADIUS_SQ: f64 = COARSE_RADIUS * COARSE_RADIUS;
const COARSE_MAX_CHUNK_RADIUS: i32 = 8;

/// Lightweight snapshot of a player's position and state inside [`SpatialPlayerGrid`].
#[derive(Clone, Copy, Debug)]
pub struct SpatialPlayerEntry {
    pub pos: Vector3<f64>,
    pub entity_id: i32,
    pub gamemode: GameMode,
    pub player_idx: usize,
}

/// Two-level spatial hash grid rebuilt from the world's player list each tick.
///
/// The fine level uses 32×32 block (2×2 chunk) cells so a 3×3 neighborhood covers
/// every position within 32 blocks horizontally. The coarse level uses 128×128
/// block (8×8 chunk) cells so a 3×3 neighborhood covers every position within
/// 128 blocks horizontally.
pub struct SpatialPlayerGrid {
    pub players: Arc<Vec<Arc<Player>>>,
    entries: Vec<SpatialPlayerEntry>,
    has_non_spectator: bool,
    /// 2-chunk (32-block) cells: `(chunk_x >> 1, chunk_z >> 1)`.
    fine_cells: FxHashMap<Vector2<i32>, Vec<usize>>,
    /// 8-chunk (128-block) cells: `(chunk_x >> 3, chunk_z >> 3)`.
    coarse_cells: FxHashMap<Vector2<i32>, Vec<usize>>,
}

impl Default for SpatialPlayerGrid {
    fn default() -> Self {
        Self {
            players: Arc::new(Vec::new()),
            entries: Vec::new(),
            has_non_spectator: false,
            fine_cells: FxHashMap::default(),
            coarse_cells: FxHashMap::default(),
        }
    }
}

impl SpatialPlayerGrid {
    /// Builds a spatial grid snapshot for `players`.
    #[must_use]
    pub fn build(players: Arc<Vec<Arc<Player>>>) -> Self {
        let mut entries = Vec::with_capacity(players.len());
        for (player_idx, player) in players.iter().enumerate() {
            let entity = player.get_entity();
            entries.push(SpatialPlayerEntry {
                pos: entity.pos.load(),
                entity_id: entity.entity_id,
                gamemode: player.gamemode.load(),
                player_idx,
            });
        }
        Self::build_from_entries(players, entries)
    }

    #[expect(clippy::rc_buffer)]
    fn build_from_entries(
        players: Arc<Vec<Arc<Player>>>,
        entries: Vec<SpatialPlayerEntry>,
    ) -> Self {
        let mut fine_cells: FxHashMap<Vector2<i32>, Vec<usize>> = FxHashMap::default();
        let mut coarse_cells: FxHashMap<Vector2<i32>, Vec<usize>> = FxHashMap::default();
        let mut has_non_spectator = false;

        for (entry_idx, entry) in entries.iter().enumerate() {
            if entry.gamemode != GameMode::Spectator {
                has_non_spectator = true;
            }
            if !is_finite_pos(entry.pos) {
                continue;
            }
            let block_x = entry.pos.x.floor() as i32;
            let block_z = entry.pos.z.floor() as i32;
            fine_cells
                .entry(Vector2::new(
                    block_x >> FINE_BLOCK_SHIFT,
                    block_z >> FINE_BLOCK_SHIFT,
                ))
                .or_default()
                .push(entry_idx);
            coarse_cells
                .entry(Vector2::new(
                    block_x >> COARSE_BLOCK_SHIFT,
                    block_z >> COARSE_BLOCK_SHIFT,
                ))
                .or_default()
                .push(entry_idx);
        }

        Self {
            players,
            entries,
            has_non_spectator,
            fine_cells,
            coarse_cells,
        }
    }

    /// Returns `true` if at least one non-spectator player exists in this snapshot.
    #[must_use]
    pub const fn has_any_non_spectator(&self) -> bool {
        self.has_non_spectator
    }

    /// Returns the squared 3D distance to the nearest non-spectator player within
    /// `max_radius_sq`, or `None` if no non-spectator player is within that distance.
    #[must_use]
    pub fn nearest_non_spectator_dist_sq(&self, pos: Vector3<f64>, max_radius_sq: f64) -> Option<f64> {
        if !self.has_non_spectator || max_radius_sq.is_nan() || max_radius_sq < 0.0 || !is_finite_pos(pos) {
            return None;
        }

        let block_x = pos.x.floor() as i32;
        let block_z = pos.z.floor() as i32;

        // 1. Check 3×3 fine cells (covers every player within 32 blocks horizontally).
        let fine_min = nearest_non_spectator_in_cells(
            &self.entries,
            &self.fine_cells,
            Vector2::new(block_x >> FINE_BLOCK_SHIFT, block_z >> FINE_BLOCK_SHIFT),
            pos,
        );
        if let Some(dist_sq) = fine_min
            && dist_sq <= FINE_RADIUS_SQ
            && dist_sq <= max_radius_sq
        {
            return Some(dist_sq);
        }
        if max_radius_sq <= FINE_RADIUS_SQ {
            return None;
        }

        // 2. Check 3×3 coarse cells (covers every player within 128 blocks horizontally).
        let coarse_min = nearest_non_spectator_in_cells(
            &self.entries,
            &self.coarse_cells,
            Vector2::new(block_x >> COARSE_BLOCK_SHIFT, block_z >> COARSE_BLOCK_SHIFT),
            pos,
        );
        if let Some(dist_sq) = coarse_min
            && dist_sq <= COARSE_RADIUS_SQ
            && dist_sq <= max_radius_sq
        {
            return Some(dist_sq);
        }
        if max_radius_sq <= COARSE_RADIUS_SQ {
            return None;
        }

        // 3. Fallback for radii beyond 128 blocks.
        let mut min_dist_sq = f64::INFINITY;
        for entry in &self.entries {
            if entry.gamemode == GameMode::Spectator {
                continue;
            }
            let dist_sq = dist_sq_3d(entry.pos, pos);
            if dist_sq < min_dist_sq {
                min_dist_sq = dist_sq;
            }
        }
        (min_dist_sq <= max_radius_sq).then_some(min_dist_sq)
    }

    /// Returns `true` if any non-spectator player is within `max_radius_sq` (3D squared distance).
    #[must_use]
    pub fn has_non_spectator_within(&self, pos: Vector3<f64>, max_radius_sq: f64) -> bool {
        if !self.has_non_spectator || max_radius_sq.is_nan() || max_radius_sq < 0.0 || !is_finite_pos(pos) {
            return false;
        }

        let block_x = pos.x.floor() as i32;
        let block_z = pos.z.floor() as i32;

        if has_non_spectator_in_cells(
            &self.entries,
            &self.fine_cells,
            Vector2::new(block_x >> FINE_BLOCK_SHIFT, block_z >> FINE_BLOCK_SHIFT),
            pos,
            max_radius_sq,
        ) {
            return true;
        }
        if max_radius_sq <= FINE_RADIUS_SQ {
            return false;
        }

        if has_non_spectator_in_cells(
            &self.entries,
            &self.coarse_cells,
            Vector2::new(block_x >> COARSE_BLOCK_SHIFT, block_z >> COARSE_BLOCK_SHIFT),
            pos,
            max_radius_sq,
        ) {
            return true;
        }
        if max_radius_sq <= COARSE_RADIUS_SQ {
            return false;
        }

        self.entries.iter().any(|entry| {
            entry.gamemode != GameMode::Spectator && dist_sq_3d(entry.pos, pos) <= max_radius_sq
        })
    }

    /// Visits every player within 3D Euclidean distance `radius` of `pos`, passing
    /// `(&Arc<Player>, dist_sq)` to `f`.
    pub fn for_each_player_in_radius<F>(&self, pos: Vector3<f64>, radius: f64, mut f: F)
    where
        F: FnMut(&Arc<Player>, f64),
    {
        self.for_each_entry_in_radius(pos, radius, |entry, dist_sq| {
            if let Some(player) = self.players.get(entry.player_idx) {
                f(player, dist_sq);
            }
        });
    }

    fn for_each_entry_in_radius<F>(&self, pos: Vector3<f64>, radius: f64, mut f: F)
    where
        F: FnMut(SpatialPlayerEntry, f64),
    {
        if self.entries.is_empty() || radius.is_nan() || radius < 0.0 || !is_finite_pos(pos) {
            return;
        }
        let radius_sq = radius * radius;
        let block_x = pos.x.floor() as i32;
        let block_z = pos.z.floor() as i32;

        if radius <= FINE_RADIUS {
            for_each_entry_in_cells(
                &self.entries,
                &self.fine_cells,
                Vector2::new(block_x >> FINE_BLOCK_SHIFT, block_z >> FINE_BLOCK_SHIFT),
                |entry| {
                    let dist_sq = dist_sq_3d(entry.pos, pos);
                    if dist_sq <= radius_sq {
                        f(entry, dist_sq);
                    }
                },
            );
        } else if radius <= COARSE_RADIUS {
            for_each_entry_in_cells(
                &self.entries,
                &self.coarse_cells,
                Vector2::new(block_x >> COARSE_BLOCK_SHIFT, block_z >> COARSE_BLOCK_SHIFT),
                |entry| {
                    let dist_sq = dist_sq_3d(entry.pos, pos);
                    if dist_sq <= radius_sq {
                        f(entry, dist_sq);
                    }
                },
            );
        } else {
            for &entry in &self.entries {
                let dist_sq = dist_sq_3d(entry.pos, pos);
                if dist_sq <= radius_sq {
                    f(entry, dist_sq);
                }
            }
        }
    }

    /// Visits every player whose chunk is within 2D Chebyshev distance `chunk_radius`
    /// of `chunk_pos` (ignoring Y).
    pub fn for_each_player_in_chunk_radius<F>(
        &self,
        chunk_pos: Vector2<i32>,
        chunk_radius: i32,
        mut f: F,
    ) where
        F: FnMut(&Arc<Player>),
    {
        if self.entries.is_empty() || chunk_radius < 0 {
            return;
        }

        let mut visit = |entry: SpatialPlayerEntry| {
            if let Some(player) = self.players.get(entry.player_idx)
                && is_within_chebyshev_distance(
                    chunk_pos,
                    player.get_entity().chunk_pos.load(),
                    chunk_radius,
                )
            {
                f(player);
            }
        };

        if chunk_radius <= FINE_MAX_CHUNK_RADIUS {
            for_each_entry_in_cells(
                &self.entries,
                &self.fine_cells,
                Vector2::new(
                    chunk_pos.x >> FINE_CHUNK_SHIFT,
                    chunk_pos.y >> FINE_CHUNK_SHIFT,
                ),
                &mut visit,
            );
        } else if chunk_radius <= COARSE_MAX_CHUNK_RADIUS {
            for_each_entry_in_cells(
                &self.entries,
                &self.coarse_cells,
                Vector2::new(
                    chunk_pos.x >> COARSE_CHUNK_SHIFT,
                    chunk_pos.y >> COARSE_CHUNK_SHIFT,
                ),
                &mut visit,
            );
        } else {
            for &entry in &self.entries {
                visit(entry);
            }
        }
    }
}

#[inline]
const fn is_finite_pos(pos: Vector3<f64>) -> bool {
    pos.x.is_finite() && pos.y.is_finite() && pos.z.is_finite()
}

#[inline]
fn dist_sq_3d(a: Vector3<f64>, b: Vector3<f64>) -> f64 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    let dz = a.z - b.z;
    dx * dx + dy * dy + dz * dz
}

fn for_each_entry_in_cells(
    entries: &[SpatialPlayerEntry],
    cells: &FxHashMap<Vector2<i32>, Vec<usize>>,
    center: Vector2<i32>,
    mut f: impl FnMut(SpatialPlayerEntry),
) {
    for dx in -1..=1 {
        let Some(cx) = center.x.checked_add(dx) else {
            continue;
        };
        for dz in -1..=1 {
            let Some(cz) = center.y.checked_add(dz) else {
                continue;
            };
            if let Some(bucket) = cells.get(&Vector2::new(cx, cz)) {
                for &entry_idx in bucket {
                    if let Some(&entry) = entries.get(entry_idx) {
                        f(entry);
                    }
                }
            }
        }
    }
}

fn nearest_non_spectator_in_cells(
    entries: &[SpatialPlayerEntry],
    cells: &FxHashMap<Vector2<i32>, Vec<usize>>,
    center: Vector2<i32>,
    pos: Vector3<f64>,
) -> Option<f64> {
    let mut min_dist_sq: Option<f64> = None;
    for_each_entry_in_cells(entries, cells, center, |entry| {
        if entry.gamemode == GameMode::Spectator {
            return;
        }
        let dist_sq = dist_sq_3d(entry.pos, pos);
        min_dist_sq = Some(min_dist_sq.map_or(dist_sq, |current| current.min(dist_sq)));
    });
    min_dist_sq
}

fn has_non_spectator_in_cells(
    entries: &[SpatialPlayerEntry],
    cells: &FxHashMap<Vector2<i32>, Vec<usize>>,
    center: Vector2<i32>,
    pos: Vector3<f64>,
    max_radius_sq: f64,
) -> bool {
    for dx in -1..=1 {
        let Some(cx) = center.x.checked_add(dx) else {
            continue;
        };
        for dz in -1..=1 {
            let Some(cz) = center.y.checked_add(dz) else {
                continue;
            };
            if let Some(bucket) = cells.get(&Vector2::new(cx, cz)) {
                for &entry_idx in bucket {
                    if let Some(entry) = entries.get(entry_idx)
                        && entry.gamemode != GameMode::Spectator
                        && dist_sq_3d(entry.pos, pos) <= max_radius_sq
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i32, x: f64, y: f64, z: f64, gamemode: GameMode) -> SpatialPlayerEntry {
        SpatialPlayerEntry {
            pos: Vector3::new(x, y, z),
            entity_id: id,
            gamemode,
            player_idx: id as usize,
        }
    }

    fn grid(entries: Vec<SpatialPlayerEntry>) -> SpatialPlayerGrid {
        SpatialPlayerGrid::build_from_entries(Arc::new(Vec::new()), entries)
    }

    #[test]
    fn empty_grid_returns_none_and_false() {
        let g = SpatialPlayerGrid::default();
        let origin = Vector3::new(0.0, 64.0, 0.0);
        assert!(!g.has_any_non_spectator());
        assert_eq!(g.nearest_non_spectator_dist_sq(origin, 128.0 * 128.0), None);
        assert!(!g.has_non_spectator_within(origin, 32.0 * 32.0));
        let mut count = 0usize;
        g.for_each_entry_in_radius(origin, 256.0, |_, _| count += 1);
        assert_eq!(count, 0);
    }

    #[test]
    fn ignores_spectators_for_non_spectator_queries() {
        let g = grid(vec![entry(1, 2.0, 64.0, 0.0, GameMode::Spectator)]);
        let origin = Vector3::new(0.0, 64.0, 0.0);
        assert!(!g.has_any_non_spectator());
        assert_eq!(g.nearest_non_spectator_dist_sq(origin, 200.0 * 200.0), None);
        assert!(!g.has_non_spectator_within(origin, 200.0 * 200.0));

        let mut seen = Vec::new();
        g.for_each_entry_in_radius(origin, 10.0, |e, d| seen.push((e.entity_id, d)));
        assert_eq!(seen, vec![(1, 4.0)]);
    }

    #[test]
    fn fine_cell_boundary_and_exact_32_blocks() {
        // Query sits right on a cell edge (x = 32.0); players sit exactly 32 blocks away on both sides.
        let g = grid(vec![
            entry(1, 0.0, 64.0, 0.0, GameMode::Survival),
            entry(2, 64.0, 64.0, 0.0, GameMode::Survival),
            entry(3, 64.1, 64.0, 0.0, GameMode::Survival),
        ]);
        let query = Vector3::new(32.0, 64.0, 0.0);
        assert_eq!(
            g.nearest_non_spectator_dist_sq(query, 32.0 * 32.0),
            Some(32.0 * 32.0)
        );
        assert!(g.has_non_spectator_within(query, 32.0 * 32.0));

        let mut ids = Vec::new();
        g.for_each_entry_in_radius(query, 32.0, |e, _| ids.push(e.entity_id));
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
    }

    #[test]
    fn fine_hit_beyond_32_does_not_mask_closer_player_in_coarse_cell() {
        // Query at (31.0, 64.0, 0.0) is in fine cell 0 (covers [-32, 64)).
        // Player 1 is at (31.0, 64.0, 40.0) -> fine cell (0, 1), dist = 40.0 (> 32.0).
        // Player 2 is at (-4.0, 64.0, 0.0) -> fine cell (-1, 0), wait: make player 1 diagonal
        // in the 3x3 fine neighborhood and player 2 strictly outside 3x3 fine cells but < dist(p1).
        // Fine cell 0 covers x in [0, 32). 3x3 covers x in [-32, 64).
        // Put query at x = 31.0:
        //   Player 1 at x = 63.0, z = 31.0 -> fine cell (1, 0), dist = sqrt(32^2 + 31^2) = 44.55.
        //   Player 2 at x = -1.0 -> in fine cell -1, dist = 32.0. To place outside 3x3 fine cells:
        //   Query at x = 0.0 (fine cell 0, 3x3 covers [-32, 64)).
        //   Player 1 at (31.0, 64.0, 31.0) -> fine cell (0, 0), dist = sqrt(1922) ≈ 43.84.
        //   Player 2 at (-33.0, 64.0, 0.0) -> fine cell (-2, 0), dist = 33.0 (< 43.84!).
        let g = grid(vec![
            entry(1, 31.0, 64.0, 31.0, GameMode::Survival),
            entry(2, -33.0, 64.0, 0.0, GameMode::Survival),
        ]);
        let query = Vector3::new(0.0, 64.0, 0.0);
        assert_eq!(g.nearest_non_spectator_dist_sq(query, 32.0 * 32.0), None);
        assert_eq!(
            g.nearest_non_spectator_dist_sq(query, 64.0 * 64.0),
            Some(33.0 * 33.0)
        );
    }

    #[test]
    fn coarse_and_global_fallback_work_at_negative_coordinates() {
        let g = grid(vec![
            entry(1, -200.0, 64.0, -200.0, GameMode::Survival),
            entry(2, -100.0, 64.0, -100.0, GameMode::Survival),
            entry(3, -500.0, 64.0, -500.0, GameMode::Creative),
        ]);
        let query = Vector3::new(-10.0, 64.0, -10.0);
        let d2 = dist_sq_3d(Vector3::new(-100.0, 64.0, -100.0), query); // 90^2 + 90^2 = 16200 ≈ 127.28^2
        assert!(d2 <= COARSE_RADIUS_SQ);
        assert_eq!(g.nearest_non_spectator_dist_sq(query, 128.0 * 128.0), Some(d2));
        assert!(g.has_non_spectator_within(query, 128.0 * 128.0));

        // Beyond 128 blocks falls back to full entry scan.
        let far_query = Vector3::new(-250.0, 64.0, -250.0);
        let d1 = dist_sq_3d(Vector3::new(-200.0, 64.0, -200.0), far_query); // 50^2 + 50^2 = 5000
        assert_eq!(
            g.nearest_non_spectator_dist_sq(far_query, 200.0 * 200.0),
            Some(d1)
        );
        assert_eq!(g.nearest_non_spectator_dist_sq(far_query, 50.0 * 50.0), None);

        // Far player beyond 128 blocks from everyone else.
        let isolated = Vector3::new(-700.0, 64.0, -500.0);
        assert_eq!(
            g.nearest_non_spectator_dist_sq(isolated, 250.0 * 250.0),
            Some(200.0 * 200.0)
        );
        assert!(g.has_non_spectator_within(isolated, 250.0 * 250.0));
        assert!(!g.has_non_spectator_within(isolated, 199.0 * 199.0));
    }

    #[test]
    fn handles_non_finite_positions_and_negative_radius() {
        let g = grid(vec![
            entry(1, f64::NAN, 64.0, 0.0, GameMode::Survival),
            entry(2, 1.0, 64.0, 0.0, GameMode::Survival),
        ]);
        let origin = Vector3::new(0.0, 64.0, 0.0);
        assert_eq!(g.nearest_non_spectator_dist_sq(origin, -1.0), None);
        assert!(!g.has_non_spectator_within(origin, f64::NAN));
        assert_eq!(
            g.nearest_non_spectator_dist_sq(Vector3::new(f64::INFINITY, 0.0, 0.0), 100.0),
            None
        );
        assert_eq!(g.nearest_non_spectator_dist_sq(origin, 10.0), Some(1.0));
    }
}
