//! Coarse 32-block (2-chunk) spatial region partitioner for O(N) parallel entity ticking.
//!
//! Occupied 32×32 block cells that are Chebyshev-1 adjacent are merged via Union-Find so
//! any two entities in different parallel regions are strictly more than 32 blocks apart.
//! Each region retains ascending vanilla entity-list order.

use std::cmp::Reverse;
use std::sync::Arc;

use pumpkin_data::entity::EntityType;
use pumpkin_util::Difficulty;
use pumpkin_util::math::vector2::Vector2;
use rustc_hash::FxHashMap;

use crate::entity::EntityBase;
use crate::plugin::PluginManager;

use super::entity_islands;

/// Bit shift mapping block coordinates to 32-block (2-chunk) coarse cells.
const COARSE_BLOCK_SHIFT: i32 = 5;

/// Output of [`partition_fast_regions`].
pub(in crate::world) struct FastRegionPlan {
    /// Connected components of parallelizable entity indices, each in ascending list order,
    /// sorted descending by length so Rayon schedules large regions first.
    pub parallel_regions: Vec<Vec<usize>>,
    /// Entity indices that must tick sequentially after the parallel regions, in ascending order.
    pub serial_tail: Vec<usize>,
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let next = self.parent[x];
            self.parent[x] = self.parent[next];
            x = next;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            // Keep the lower root so component roots do not depend on union order.
            self.parent[ra.max(rb)] = ra.min(rb);
        }
    }
}

const fn coarse_cell(x: f64, z: f64) -> Option<Vector2<i32>> {
    if !x.is_finite() || !z.is_finite() {
        return None;
    }
    let bx = x.floor() as i32;
    let bz = z.floor() as i32;
    Some(Vector2::new(
        bx >> COARSE_BLOCK_SHIFT,
        bz >> COARSE_BLOCK_SHIFT,
    ))
}

fn must_tick_serially(
    entity: &dyn EntityBase,
    plugins: &PluginManager,
    difficulty: Difficulty,
    command_blocks_work: bool,
) -> bool {
    let base = entity.get_entity();
    base.entity_type == &EntityType::MINECART
        || (command_blocks_work && base.entity_type == &EntityType::COMMAND_BLOCK_MINECART)
        || (difficulty == Difficulty::Peaceful
            && !base.entity_type.allowed_in_peaceful
            && entity.get_mob().is_some())
        || base.has_vehicle()
        || base.has_passengers()
        || entity_islands::has_global_tick_reach(entity)
        || entity
            .get_mob()
            .is_some_and(|mob| mob.requires_serial_tick(plugins))
}

fn build_regions(
    cell_map: &FxHashMap<Vector2<i32>, usize>,
    parallel_items: Vec<(usize, usize)>,
    serial_tail: Vec<usize>,
) -> FastRegionPlan {
    let num_cells = cell_map.len();
    if num_cells == 0 {
        return FastRegionPlan {
            parallel_regions: Vec::new(),
            serial_tail,
        };
    }

    let mut uf = UnionFind::new(num_cells);
    for (&cell, &cell_id) in cell_map {
        // Checking these 4 forward neighbors covers all 8 Chebyshev-1 neighbors symmetrically.
        let neighbors = [
            cell.x.checked_add(1).map(|nx| Vector2::new(nx, cell.y)),
            cell.x
                .checked_sub(1)
                .zip(cell.y.checked_add(1))
                .map(|(nx, nz)| Vector2::new(nx, nz)),
            cell.y.checked_add(1).map(|nz| Vector2::new(cell.x, nz)),
            cell.x
                .checked_add(1)
                .zip(cell.y.checked_add(1))
                .map(|(nx, nz)| Vector2::new(nx, nz)),
        ];
        for neighbor in neighbors.into_iter().flatten() {
            if let Some(&neighbor_id) = cell_map.get(&neighbor) {
                uf.union(cell_id, neighbor_id);
            }
        }
    }

    let mut root_to_region: Vec<Option<usize>> = vec![None; num_cells];
    let mut parallel_regions: Vec<Vec<usize>> = Vec::new();
    for (cell_id, idx) in parallel_items {
        let root = uf.find(cell_id);
        let region_idx = root_to_region[root].unwrap_or_else(|| {
            let new_idx = parallel_regions.len();
            parallel_regions.push(Vec::new());
            root_to_region[root] = Some(new_idx);
            new_idx
        });
        parallel_regions[region_idx].push(idx);
    }

    parallel_regions.sort_by_key(|region| Reverse(region.len()));

    FastRegionPlan {
        parallel_regions,
        serial_tail,
    }
}

/// Partitions `tickable` entities into spatially separated 32-block connected components
/// plus a sequential tail for entities with global, mounted, or serial-only requirements.
#[must_use]
pub(in crate::world) fn partition_fast_regions(
    tickable: &[&Arc<dyn EntityBase>],
    plugins: &PluginManager,
    difficulty: Difficulty,
    command_blocks_work: bool,
) -> FastRegionPlan {
    let mut cell_map: FxHashMap<Vector2<i32>, usize> = FxHashMap::default();
    let mut parallel_items: Vec<(usize, usize)> = Vec::with_capacity(tickable.len());
    let mut serial_tail = Vec::new();

    for (idx, entity) in tickable.iter().enumerate() {
        let pos = entity.get_entity().pos.load();
        if must_tick_serially(entity.as_ref(), plugins, difficulty, command_blocks_work) {
            serial_tail.push(idx);
            continue;
        }
        let Some(cell) = coarse_cell(pos.x, pos.z) else {
            serial_tail.push(idx);
            continue;
        };
        let next_id = cell_map.len();
        let cell_id = *cell_map.entry(cell).or_insert(next_id);
        parallel_items.push((cell_id, idx));
    }

    build_regions(&cell_map, parallel_items, serial_tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn partition_positions(positions: &[Option<(f64, f64)>]) -> FastRegionPlan {
        let mut cell_map: FxHashMap<Vector2<i32>, usize> = FxHashMap::default();
        let mut parallel_items = Vec::with_capacity(positions.len());
        let mut serial_tail = Vec::new();

        for (idx, maybe_pos) in positions.iter().enumerate() {
            let Some((x, z)) = *maybe_pos else {
                serial_tail.push(idx);
                continue;
            };
            let Some(cell) = coarse_cell(x, z) else {
                serial_tail.push(idx);
                continue;
            };
            let next_id = cell_map.len();
            let cell_id = *cell_map.entry(cell).or_insert(next_id);
            parallel_items.push((cell_id, idx));
        }

        build_regions(&cell_map, parallel_items, serial_tail)
    }

    #[test]
    fn separates_100_distant_towns_into_100_disjoint_regions() {
        // 100 towns spaced 400 blocks apart with mobs spread ±150 blocks around each town
        // (100-block gap between neighboring towns' loaded mobs).
        let offsets = [
            -150.0, -120.0, -90.0, -60.0, -30.0, 0.0, 30.0, 60.0, 90.0, 120.0, 150.0,
        ];
        let mut positions = Vec::with_capacity(100 * offsets.len());
        for town in 0..100 {
            let center = f64::from(town) * 400.0;
            for offset in offsets {
                positions.push(Some((center + offset, 0.0)));
            }
        }
        let plan = partition_positions(&positions);
        assert_eq!(plan.parallel_regions.len(), 100);
        assert!(plan.serial_tail.is_empty());
        assert!(
            plan.parallel_regions
                .iter()
                .all(|region| region.len() == offsets.len())
        );
        let mut seen: Vec<usize> = plan.parallel_regions.into_iter().flatten().collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..positions.len()).collect::<Vec<_>>());
    }

    #[test]
    fn separates_100_towns_with_64_block_gap() {
        // ±168 blocks around 400-block town centers leaves a 64-block gap between towns.
        let offsets = [
            -168.0, -140.0, -110.0, -80.0, -50.0, -20.0, 10.0, 40.0, 70.0, 100.0, 130.0, 160.0,
            168.0,
        ];
        let mut positions = Vec::with_capacity(100 * offsets.len());
        for town in 0..100 {
            let center = f64::from(town) * 400.0;
            for offset in offsets {
                positions.push(Some((center + offset, 0.0)));
            }
        }
        let plan = partition_positions(&positions);
        assert_eq!(plan.parallel_regions.len(), 100);
        assert!(plan.serial_tail.is_empty());
    }

    #[test]
    fn merges_entities_32_to_63_blocks_apart_and_separates_65_plus() {
        // Adjacent 32-block cells (32..=63 block separation from origin) merge.
        assert_eq!(
            partition_positions(&[Some((0.0, 0.0)), Some((32.0, 0.0))])
                .parallel_regions
                .len(),
            1
        );
        assert_eq!(
            partition_positions(&[Some((0.0, 0.0)), Some((63.0, 0.0))])
                .parallel_regions
                .len(),
            1
        );
        // Non-adjacent cells (>= 65 blocks apart) stay separate.
        assert_eq!(
            partition_positions(&[Some((0.0, 0.0)), Some((65.0, 0.0))])
                .parallel_regions
                .len(),
            2
        );
        assert_eq!(
            partition_positions(&[Some((10.0, 0.0)), Some((75.0, 0.0))])
                .parallel_regions
                .len(),
            2
        );
        assert_eq!(
            partition_positions(&[Some((31.0, 0.0)), Some((96.0, 0.0))])
                .parallel_regions
                .len(),
            2
        );
    }

    #[test]
    fn merges_chebyshev_adjacent_cells_and_separates_gap_cells() {
        // Cells (0,0), (1,0), (0,1), (-1,1) form one connected component.
        // Cell (3,0) is separated by empty column x=64..96.
        let positions = [
            Some((10.0, 10.0)),   // 0: cell (0, 0)
            Some((42.0, 10.0)),   // 1: cell (1, 0) - east neighbor
            Some((100.0, 10.0)),  // 2: cell (3, 0) - disjoint
            Some((10.0, 42.0)),   // 3: cell (0, 1) - south neighbor
            Some((-10.0, 42.0)),  // 4: cell (-1, 1) - south-west neighbor
            Some((110.0, 20.0)),  // 5: cell (3, 0) - same disjoint town
            Some((-25.0, 42.0)),  // 6: cell (-1, 1) - merged cluster
        ];
        let plan = partition_positions(&positions);
        assert_eq!(plan.parallel_regions.len(), 2);
        // Sorted descending by region length: 5 entities in merged cluster, 2 in town at (3,0).
        assert_eq!(plan.parallel_regions[0], vec![0, 1, 3, 4, 6]);
        assert_eq!(plan.parallel_regions[1], vec![2, 5]);
        assert!(plan.serial_tail.is_empty());
    }

    #[test]
    fn routes_non_finite_and_serial_entries_to_serial_tail_in_order() {
        let positions = [
            None,
            Some((0.0, 0.0)),
            Some((f64::NAN, 0.0)),
            Some((300.0, 0.0)),
            Some((0.0, f64::INFINITY)),
            Some((f64::NEG_INFINITY, 10.0)),
            None,
        ];
        let plan = partition_positions(&positions);
        assert_eq!(plan.serial_tail, vec![0, 2, 4, 5, 6]);
        assert_eq!(plan.parallel_regions.len(), 2);
    }

    #[test]
    fn preserves_ascending_order_across_transitive_chain_merge() {
        // Indices interleaved across two cells that are only bridged by index 4 in the middle.
        let positions = [
            Some((10.0, 10.0)), // 0: cell (0, 0)
            Some((70.0, 10.0)), // 1: cell (2, 0)
            Some((20.0, 20.0)), // 2: cell (0, 0)
            Some((80.0, 20.0)), // 3: cell (2, 0)
            Some((40.0, 15.0)), // 4: cell (1, 0) - bridges (0,0) and (2,0)
        ];
        let plan = partition_positions(&positions);
        assert_eq!(plan.parallel_regions.len(), 1);
        assert_eq!(plan.parallel_regions[0], vec![0, 1, 2, 3, 4]);
    }
}
